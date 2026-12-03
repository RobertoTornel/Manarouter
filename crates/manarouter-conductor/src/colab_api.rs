//! # colab_api.rs — the Google consumer Colab lane
//!
//! This module speaks to **consumer Colab** (`https://colaboratory.googleapis.com`), the notebook
//! service a personal Google account signs into — **not** Colab Enterprise. There are no
//! `projects/*/locations/*` resource paths, no notebook templates, and no `NVIDIA_*` accelerator
//! ids here. Runtime endpoints are `v1beta`; the long-running-operation endpoints are `v1`. The
//! OAuth scopes are the consumer ones: `https://www.googleapis.com/auth/colaboratory` (full) and
//! `https://www.googleapis.com/auth/colaboratory.readonly` (read-only).
//!
//! ## Routes owned by this module
//!
//! The lane is deliberately **not merged into `api::guarded_router` yet** — see "How to wire it"
//! below. Once merged, every route sits behind the control-plane guard (loopback/tailnet peer
//! check, origin check, then panel session) exactly like the other `/api/...` groups:
//!
//! | Route | Method | What it does |
//! |---|---|---|
//! | `/api/gpu/lanes/colab` | GET | lane status: OAuth credential state, billing model, capabilities |
//! | `/api/gpu/lanes/colab/specs` | GET | eligible `RuntimeSpec`s, discovered from `GET /v1beta/runtimespecs` |
//! | `/api/gpu/lanes/colab/runtimes` | GET | list runtimes (Google `GET /v1beta/runtimes`), summarized |
//! | `/api/gpu/lanes/colab/runtimes` | POST | create a runtime (Google `POST /v1beta/runtimes?requestId=<uuid4>`) |
//! | `/api/gpu/lanes/colab/runtimes/{id}` | GET | one runtime (Google `GET /v1beta/runtimes/{id}`) |
//! | `/api/gpu/lanes/colab/runtimes/{id}` | DELETE | delete a runtime (Google `DELETE /v1beta/runtimes/{id}?requestId=<uuid4>`) |
//! | `/api/gpu/lanes/colab/subscription` | GET | the account's subscription (Google `GET /v1beta/subscription`) |
//! | `/api/gpu/lanes/colab/operations/{name}` | GET | fetch an LRO (Google `GET /v1/operations/{name}`) |
//! | `/api/gpu/lanes/colab/operations/{name}/wait` | GET | long-poll (Google `GET /v1/operations/{name}:wait?timeout=…`) |
//! | `/api/gpu/lanes/colab/sessions` | POST | start a `finetune` / `custom` job on a **running** runtime |
//! | `/api/gpu/lanes/colab/sessions` | GET | the local job registry (this process's state only) |
//! | `/api/gpu/lanes/colab/sessions/{id}` | GET | one job, with its event log |
//! | `/api/gpu/lanes/colab/sessions/{id}` | DELETE | forget a job (best-effort kernel interrupt) |
//! | `/api/gpu/lanes/colab/sessions/{id}/wait` | GET | drive a job until it reaches a terminal state |
//! | `/api/gpu/lanes/colab/serving` | GET | the serving facts: the documented refusal and why |
//! | `/api/gpu/lanes/colab/serving` | POST | **always refused**, with the named reason |
//!
//! ## What this module refuses to do
//!
//! * **No runtime is created by anything but an explicit operator action.** `POST .../runtimes`
//!   maps one-to-one onto Google's create endpoint; nothing here auto-creates a runtime so that a
//!   job can run. Consumer runtimes bill **Colab compute units**, not Cloud billing, and this API
//!   exposes no read of the remaining balance — the module reports `compute_units_remaining:
//!   "unknown"` rather than inventing a number.
//! * **No fabricated upstream endpoints.** Every upstream path in this file is either one of the
//!   documented `colaboratory.googleapis.com` routes or a documented Jupyter Server REST route
//!   (`/api/kernels`, `/api/kernels/{id}`, `/api/contents/{path}`, `/files/{path}`). Where a
//!   mechanism is not documented — a public ingress for API-created runtimes — the module refuses
//!   with a named reason ([`SERVING_REFUSAL_REASON`]) instead of pretending.
//! * **No credential ever leaves the vault's scope.** The OAuth grant is stored as one vault
//!   document; responses carry only its id and scope list. Error strings are built from status
//!   codes and the *upstream* error body, never from the Authorization header.
//! * **No invented OAuth client for the *operator*.** The browser sign-in
//!   (`POST /api/gpu/lanes/colab/login`) uses Google's *published* colab-cli installed-app
//!   client — a documented, Apache-2.0 fact, not a guess — because that is the only client a
//!   third-party Colab client has. A grant written by hand may name its own client instead, and
//!   the lane never overwrites one. The grant document still carries `client_id`/`client_secret`
//!   when a refresh must be minted; the lane embeds no *other* client.
//!
//! ## The quota project
//!
//! Consumer Colab refuses a user credential that names no quota project, and Google's own
//! colab-cli satisfies that by pinning **its** project (`1014160490159`) because it calls
//! `colab.pa.googleapis.com`, where Google pays. A third-party client cannot borrow that
//! project: Google answers `403 Caller does not have required permission to use project
//! 1014160490159`. So the grant carries an optional `quota_project`, and the lane sends it as
//! `x-goog-user-project`. Absent, the published value is sent and the 403 names the project to
//! fix — a failure that reads as an instruction instead of a mystery.
//!
//! ## The job layer
//!
//! `finetune` and `custom` jobs ride **only documented mechanisms**: the runtime's
//! `connectionInfo` (`url` + `proxyToken`) authenticates a stock Jupyter Server; the script is
//! uploaded with the documented `PUT /api/contents/{path}` (chunked, `chunk` / `chunkIdx` /
//! `moreChunks`, base64); execution is the documented `execute_request` kernel message on the
//! `/api/kernels/{kernel_id}/channels` WebSocket, answered by `status: idle` on IOPub; outputs
//! are fetched with the documented `GET {url}/files/{path}`. Execution is isolated behind
//! [`RuntimeExecutor`] so every wire-level claim is testable offline.
//!
//! ## How to wire it (the injection pattern)
//!
//! `ColabState` is a separate state object, exactly like `lane_kaggle::KaggleState`. The lane is
//! not registered in the router because its credential source is not settled: the OAuth grant's
//! shape, and whether it arrives through the OAuth credential store, an account record, or a
//! future config field, must be decided by whoever wires the routes. This module defines
//! [`CredentialResolver`], the trait that source must satisfy, and
//! [`ColabState::with_vault_resolver`], a vault-backed implementation for the documented grant
//! document. Wiring, once decided, is one field and one merge:
//!
//! ```ignore
//! // state.rs:      pub colab: crate::colab_api::ColabState,
//! // api.rs, guarded_router:
//! .merge(crate::colab_api::routes(state.colab.clone()))
//! ```
//!
//! Until then the module compiles, its tests run, and nothing on the control plane reaches Google.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::api::{error_body, sync_client, JsonBody};
use crate::state::AppState;
use http_body_util::BodyExt as _;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The consumer Colab API root. `v1beta` hosts the runtime resources; `v1` hosts the operations.
pub const COLAB_API_ROOT: &str = "https://colaboratory.googleapis.com";

/// Full OAuth scope: every runtime action, including create and delete.
pub const COLAB_SCOPE_FULL: &str = "https://www.googleapis.com/auth/colaboratory";

/// Read-only OAuth scope: listing and fetching, never mutating.
pub const COLAB_SCOPE_READONLY: &str = "https://www.googleapis.com/auth/colaboratory.readonly";

/// Whether a grant's recorded scopes cover what the call needs.
///
/// The full `colaboratory` scope is a superset of the read-only one: a credential Google lets
/// write runtimes may certainly list them, so a read is satisfied by either scope. A write is
/// never satisfied by the read-only scope. Google's own consent screen returns `colaboratory`
/// when the full scope is granted, so insisting on the literal read-only string for a read
/// would report `scope_insufficient` about a grant that can do everything.
fn scope_satisfies(present: &[String], required: &str, write: bool) -> bool {
    if present.iter().any(|s| s == required) {
        return true;
    }
    !write && present.iter().any(|s| s == COLAB_SCOPE_FULL)
}

/// The quota project Google's own colab-cli pins on every Colab API call.
///
/// Consumer Colab refuses a user credential that carries no quota project. The value is Colab's
/// project id, published in Google's colab-cli (see the module docs) — not the operator's, and
/// not a secret: it is the project the request is billed against.
const COLAB_QUOTA_PROJECT: &str = "1014160490159";

/// The vault id holding the Colab OAuth grant, when no per-deployment override is configured.
///
/// Derived, never accepted from the client — the same rule `gpu_api::rental_credential_id`
/// follows, so no caller can aim this module at another module's credential.
pub const COLAB_CREDENTIAL_ID: &str = "colab:oauth";

/// One request body chunk, as the documented Jupyter `PUT /api/contents/{path}` accepts.
pub const MAX_CHUNK_BYTES: usize = 50 * 1024 * 1024;

/// Why `serving` is refused. A stable string, so callers and UIs can branch on it.
pub const SERVING_REFUSAL_REASON: &str = "no_documented_ingress";

/// The human sentence that goes with [`SERVING_REFUSAL_REASON`].
pub const SERVING_REFUSAL_EXPLANATION: &str = "the consumer Colab API creates runtimes with no public ingress; connectionInfo.url is reachable only through the proxy token issued to the creating session, so Manarouter cannot accept inference traffic it cannot route to";

/// How long one upstream call may take, in total, across connect + request + body.
const UPSTREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The largest body this module will buffer from upstream, so a confused peer cannot exhaust memory.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// The workload kinds a session may run. `serving` is deliberately absent: it is refused before
/// the registry is ever consulted, because there is no documented ingress to route traffic to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadKind {
    /// Run a fine-tune script produced elsewhere and fetch its outputs.
    Finetune,
    /// Run an operator-supplied script and fetch its outputs.
    Custom,
}

impl WorkloadKind {
    /// The wire spelling, for summaries and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finetune => "finetune",
            Self::Custom => "custom",
        }
    }

    /// Every kind, for the status document.
    pub const ALL: [&'static str; 2] = ["finetune", "custom"];
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Everything that can go wrong in this module, mapped onto the conductor's error envelope
/// (`{"error": {"code", "message", "details"}}` — see `api::error_body`).
#[derive(Debug)]
pub enum ColabError {
    /// No OAuth credential could be resolved. 503: the lane is not ready; the caller did nothing wrong.
    NoCredential(String),
    /// The vault could not be read, or the grant document is missing a usable token. 500.
    CredentialRead(String),
    /// The credential exists but lacks the scope this call needs. 403.
    ScopeInsufficient {
        required: &'static str,
        present: Vec<String>,
    },
    /// The runtime exists but carries no usable `connectionInfo` (or its token expired). 409.
    RuntimeNotConnected(String),
    /// A Jupyter step failed. 502: the upstream answered, badly.
    Jupyter(String),
    /// Google answered with a non-success status. 502, with the status in the details.
    Upstream(u16, String),
    /// The upstream never answered within the timeout. 504.
    Timeout(String),
    /// A local job id this process never issued. 404.
    JobNotFound(String),
    /// Serving is physically impossible per the documented API, not merely unimplemented. 501.
    ServingRefused,
    /// A request this module validates itself. 400.
    Bad(String),
    /// Something that should not happen. 500.
    Internal(String),
}

impl std::fmt::Display for ColabError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCredential(m) => write!(f, "{m}"),
            Self::CredentialRead(m) => write!(f, "{m}"),
            Self::ScopeInsufficient { required, .. } => {
                write!(f, "the credential lacks the scope `{required}`")
            }
            Self::RuntimeNotConnected(m) => write!(f, "{m}"),
            Self::Jupyter(m) => write!(f, "the runtime's Jupyter server refused: {m}"),
            Self::Upstream(status, m) => write!(f, "Colab answered {status}: {m}"),
            Self::Timeout(m) => write!(f, "{m}"),
            Self::JobNotFound(m) => write!(f, "{m}"),
            Self::ServingRefused => write!(f, "{SERVING_REFUSAL_EXPLANATION}"),
            Self::Bad(m) => write!(f, "{m}"),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for ColabError {}

impl ColabError {
    /// The wire code, the word the error envelope's `error.code` carries.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoCredential(_) => "colab_oauth_unavailable",
            Self::CredentialRead(_) => "colab_credential_unreadable",
            Self::ScopeInsufficient { .. } => "colab_scope_insufficient",
            Self::RuntimeNotConnected(_) => "colab_runtime_not_connected",
            Self::Jupyter(_) => "colab_jupyter_error",
            Self::Upstream(_, _) => "colab_upstream_error",
            Self::Timeout(_) => "colab_upstream_timeout",
            Self::JobNotFound(_) => "colab_job_not_found",
            Self::ServingRefused => "serving_unavailable",
            Self::Bad(_) => "invalid_request",
            Self::Internal(_) => "internal_error",
        }
    }

    /// The HTTP status this error maps to.
    pub fn status(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Self::NoCredential(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::CredentialRead(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::ScopeInsufficient { .. } => StatusCode::FORBIDDEN,
            Self::RuntimeNotConnected(_) => StatusCode::CONFLICT,
            Self::Jupyter(_) | Self::Upstream(_, _) => StatusCode::BAD_GATEWAY,
            Self::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
            Self::JobNotFound(_) => StatusCode::NOT_FOUND,
            Self::ServingRefused => StatusCode::NOT_IMPLEMENTED,
            Self::Bad(_) => StatusCode::BAD_REQUEST,
        }
    }

    /// Structured details, so a UI can render a scope problem or an upstream refusal without
    /// re-parsing the sentence.
    pub fn details(&self) -> Vec<Value> {
        match self {
            Self::ScopeInsufficient { required, present } => {
                vec![json!({ "required_scope": required, "present_scopes": present })]
            }
            Self::Upstream(status, _) => vec![json!({ "upstream_status": status })],
            Self::ServingRefused => vec![json!({ "reason": SERVING_REFUSAL_REASON })],
            _ => Vec::new(),
        }
    }
}

impl IntoResponse for ColabError {
    fn into_response(self) -> Response {
        let status = self.status();
        (
            status,
            Json(error_body(self.code(), self.to_string(), self.details())),
        )
            .into_response()
    }
}

type ColabResult<T> = Result<T, ColabError>;

// ---------------------------------------------------------------------------
// Credential resolution
// ---------------------------------------------------------------------------

/// The parts of an OAuth grant this module needs, in memory only.
///
/// Built from the vault document (or any future source) and consumed by the request builder; it
/// never reaches a response, a log line, or a serialized form.
#[derive(Clone)]
pub struct OAuthGrant {
    /// Bearer token for the `Authorization: Bearer` header.
    pub access_token: String,
    /// The scopes the grant actually carries, used for pre-flight refusals.
    pub scopes: Vec<String>,
    /// Whether a refresher exists that could mint a new access token.
    pub can_refresh: bool,
    /// The project the upstream call declares, sent as `x-goog-user-project`.
    pub quota_project: String,
}

impl std::fmt::Debug for OAuthGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual, never derived: a derived Debug would print the access token into every
        // `expect_err`, log line, and test failure that touches the type.
        f.debug_struct("OAuthGrant")
            .field("access_token", &"<redacted>")
            .field("scopes", &self.scopes)
            .field("can_refresh", &self.can_refresh)
            .finish()
    }
}

/// Where a Colab OAuth grant comes from.
///
/// This is the seam between "the module" and "the credential source nobody has decided yet". The
/// wiring step implements this trait against whatever it settles on — the vault, the OAuth
/// credential store, a config field — and hands the implementation to
/// [`ColabState::with_resolver`]. This module performs **no** interactive OAuth flow and embeds
/// **no** default client id.
#[async_trait::async_trait]
pub trait CredentialResolver: Send + Sync {
    /// Resolve the grant for a runtime action. `write` selects which scope is required; the
    /// implementation is free to mint, refresh, or refuse.
    async fn resolve(&self, write: bool) -> Result<OAuthGrant, ColabError>;
}

/// A resolver that always answers "no credential".
///
/// The default state: status reports `needs_oauth`, and every upstream call is refused locally
/// without touching the network.
pub struct NoCredentialResolver;

#[async_trait::async_trait]
impl CredentialResolver for NoCredentialResolver {
    async fn resolve(&self, _write: bool) -> Result<OAuthGrant, ColabError> {
        Err(ColabError::NoCredential(
            "no Colab OAuth credential is configured; store the grant in the vault (or wire a resolver) before calling this lane".to_owned(),
        ))
    }
}

/// The shape of the vault document that holds the Colab OAuth grant.
///
/// Written by whoever obtains the grant — today the operator, through the panel's rental-account
/// form (`POST /api/gpu/apply` action `create-account`, platform `colab`), which validates it with
/// [`validate_grant_document`] and stores it at [`COLAB_CREDENTIAL_ID`]. Read here, never
/// rewritten by this module, never logged, never echoed: a `Debug` or `Serialize` of a grant is
/// a credential on the wire, so nothing in this file produces one.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ColabGrantDocument {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    /// Epoch milliseconds at which `access_token` stops being usable.
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The project a Colab API call is billed against, sent as `x-goog-user-project`.
    ///
    /// Consumer Colab refuses a user credential that names no quota project. Google's own
    /// colab-cli pins **its** project id (`1014160490159`) because it lives in
    /// `colab.pa.googleapis.com`, where Google pays; a third-party client using the published
    /// installed-app client cannot borrow that project — Google answers 403 "Caller does not
    /// have required permission to use project 1014160490159". So this is the field an operator
    /// points at their own project. Absent, the header is sent with Google's published value,
    /// and the 403 names exactly what to fix.
    #[serde(default)]
    pub quota_project: Option<String>,
}

impl ColabGrantDocument {
    /// The quota project to send, falling back to Google's published colab-cli project.
    ///
    /// The fallback keeps the failure mode informative rather than mysterious: Google answers
    /// that specific 403 and names the project, which is the instruction to set this field.
    pub fn quota_project(&self) -> &str {
        self.quota_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(COLAB_QUOTA_PROJECT)
    }
}

/// Validate one field of an incoming grant document before it is stored.
///
/// The rule is deliberately narrow, because this is a credential write: a field that is present
/// must have the type the document declares, and an absent field stays absent rather than being
/// normalised into an empty string. The value itself is never echoed — the message names the
/// field and what was wrong with it, never what it contained.
///
/// `pub(crate)` because the credential write path lives in `gpu_api` (one write path for every
/// platform's account form), and validation belongs to this module, which owns the document.
pub(crate) fn grant_field_problem(field: &str, value: &Value) -> Option<String> {
    // `expires_at` is the document's only numeric field; everything else is a string.
    if field == "expires_at" {
        return match value {
            Value::Null => None,
            Value::Number(number) if number.is_i64() || number.is_u64() => None,
            _ => Some(
                "the grant field `expires_at` must be an integer count of milliseconds since the Unix epoch"
                    .to_owned(),
            ),
        };
    }
    match value {
        Value::Null => None,
        Value::String(text) if text.trim().is_empty() => Some(format!(
            "the grant field `{field}` is present but empty; omit it instead, so the lane can tell an absent field from a blank one"
        )),
        Value::String(_) => None,
        _ => Some(format!(
            "the grant field `{field}` must be a string, so the grant document keeps the shape the lane reads"
        )),
    }
}

/// Validate a whole incoming grant document, before anything is written to the vault.
///
/// The single rule a caller cannot work around: **an `access_token` is required**. Without one
/// the lane has nothing to send and reports `needs_oauth` forever, which is exactly the state
/// this write exists to end — so a document with no token is refused at the door rather than
/// stored and discovered later as a lane that never becomes ready. `scopes`, when present, must
/// be a list of strings: the lane pre-flights its write calls against that list.
pub fn validate_grant_document(document: &ColabGrantDocument) -> Result<(), ColabError> {
    let Some(token) = document.access_token.as_deref() else {
        return Err(ColabError::Bad(
            "the grant document needs an `access_token`: the OAuth access token the lane sends as a bearer credential. Mint one with the documented Google OAuth flow for the consumer Colab scopes first"
                .to_owned(),
        ));
    };
    if token.trim().is_empty() {
        return Err(ColabError::Bad(
            "the grant document's `access_token` is empty; paste the token itself".to_owned(),
        ));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(ColabError::Bad(
            "the grant document's `access_token` contains whitespace; it is sent verbatim in the Authorization header, so a stray space or newline would corrupt the request"
                .to_owned(),
        ));
    }
    if let Some(problem) = document
        .client_id
        .as_deref()
        .filter(|value| value.trim().is_empty())
        .map(|_| "the grant field `client_id` is present but empty; omit it instead".to_owned())
    {
        return Err(ColabError::Bad(problem));
    }
    Ok(())
}

/// Name every field of a parsed grant document whose value does not have the type the
/// document declares.
///
/// serde reports a type mismatch as "invalid type: string, expected i64" — the type, but not
/// always the field. A credential refusal is read once, in a dialog, so each problem is named
/// by its field. Values are never included: the field name and the expected type are enough to
/// fix a form, and the message must stay safe to render next to the value it refused.
pub fn grant_document_field_problems(document: &ColabGrantDocument) -> Option<String> {
    let mut problems: Vec<String> = Vec::new();
    let mut string_field = |name: &str, value: &Option<String>| {
        if value
            .as_deref()
            .map(str::trim)
            .map(str::is_empty)
            .unwrap_or(false)
        {
            problems.push(format!(
                "the grant field `{name}` is present but empty; omit it instead, so the lane can tell an absent field from a blank one"
            ));
        }
    };
    string_field("client_id", &document.client_id);
    string_field("client_secret", &document.client_secret);
    string_field("refresh_token", &document.refresh_token);
    string_field("access_token", &document.access_token);
    if let Some(expires_at) = document.expires_at {
        if expires_at < 0 {
            problems.push(
                "the grant field `expires_at` must be a count of milliseconds since the Unix epoch, not a negative number"
                    .to_owned(),
            );
        }
    }
    if document.scopes.iter().any(|scope| scope.trim().is_empty()) {
        problems.push(
            "the grant field `scopes` must be a list of scope URLs, and none of them may be blank"
                .to_owned(),
        );
    }
    if problems.is_empty() {
        None
    } else {
        Some(problems.join("; "))
    }
}

/// What the lane reports about the stored grant, and nothing else.
///
/// Shared by the status route and by the write path's answer, so the panel cannot be told
/// "recorded" by one and shown `needs_oauth` by the other. The secret material never reaches
/// this function: it takes the resolver's verdict, not the grant.
pub(crate) async fn lane_oauth_state(state: &ColabState) -> Value {
    match state.resolver.resolve(false).await {
        Ok(grant) => json!({
            "state": "ready",
            "credential_id": state.credential_id,
            "can_refresh": grant.can_refresh,
            "scopes": grant.scopes,
        }),
        Err(ColabError::NoCredential(_)) => {
            let help = format!(
                "store the OAuth grant in the vault (id `{}`) or wire a CredentialResolver; no default client is embedded",
                state.credential_id,
            );
            json!({
                "state": "needs_oauth",
                "credential_id": state.credential_id,
                "help": help,
            })
        }
        Err(ColabError::ScopeInsufficient { required, present }) => json!({
            "state": "scope_insufficient",
            "credential_id": state.credential_id,
            "required_scope": required,
            "present_scopes": present,
        }),
        Err(e) => json!({
            "state": "credential_error",
            "credential_id": state.credential_id,
            "detail": e.to_string(),
        }),
    }
}

/// The vault-backed resolver, for the documented grant document.
///
/// Uses the same read-with-refresh pattern `oauth_token::credential_and_context` uses: the
/// conductor's vault handle is a startup snapshot, so a miss re-reads the file once before
/// reporting the credential absent.
pub struct VaultCredentialResolver {
    vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: String,
}

impl VaultCredentialResolver {
    /// Build a resolver for the default vault id, [`COLAB_CREDENTIAL_ID`].
    pub fn new(vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>) -> Self {
        Self::with_id(vault, COLAB_CREDENTIAL_ID.to_owned())
    }

    /// Build a resolver for an explicit vault id.
    pub fn with_id(
        vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
        credential_id: String,
    ) -> Self {
        Self {
            vault,
            credential_id,
        }
    }
}

#[async_trait::async_trait]
impl CredentialResolver for VaultCredentialResolver {
    async fn resolve(&self, write: bool) -> Result<OAuthGrant, ColabError> {
        let vault = self.vault.lock().await;
        let stored = match vault.get(&self.credential_id) {
            Ok(Some(value)) => value,
            Ok(None) => {
                return Err(ColabError::NoCredential(format!(
                    "the vault holds no Colab credential at `{}`",
                    self.credential_id
                )))
            }
            Err(e) => {
                return Err(ColabError::CredentialRead(format!(
                    "the vault could not be read: {e}"
                )))
            }
        };
        drop(vault);
        let document: ColabGrantDocument = serde_json::from_str(&stored).map_err(|e| {
            ColabError::CredentialRead(format!(
                "the Colab credential is not a valid grant document: {e}"
            ))
        })?;
        let access_token = document.access_token.clone().ok_or_else(|| {
            ColabError::CredentialRead(
                "the grant document carries no access_token; mint one with the documented flow first"
                    .to_owned(),
            )
        })?;
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default();
        if let Some(expires_at) = document.expires_at {
            if expires_at <= now_millis && document.refresh_token.is_none() {
                return Err(ColabError::CredentialRead(
                    "the stored access token is expired and the grant carries no refresh_token; mint a new one"
                        .to_owned(),
                ));
            }
        }
        let required = if write {
            COLAB_SCOPE_FULL
        } else {
            COLAB_SCOPE_READONLY
        };
        if !document.scopes.is_empty() && !scope_satisfies(&document.scopes, required, write) {
            return Err(ColabError::ScopeInsufficient {
                required,
                present: document.scopes.clone(),
            });
        }
        let quota_project = document.quota_project().to_owned();
        let can_refresh = document.refresh_token.is_some();
        Ok(OAuthGrant {
            access_token,
            scopes: document.scopes,
            can_refresh,
            quota_project,
        })
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Per-lane state, owned by whoever wires the routes: [`ColabState::new`] for the default
/// (credential-less) shape, [`ColabState::with_resolver`] to inject a real credential source.
#[derive(Clone)]
pub struct ColabState {
    resolver: Arc<dyn CredentialResolver>,
    /// Names the grant's vault id in reports; never a secret itself.
    credential_id: String,
    /// Local job registry, keyed by job id.
    jobs: Arc<tokio::sync::RwLock<BTreeMap<String, JobRecord>>>,
    /// The executor: the only place this module touches Jupyter, so tests can stub it.
    executor: Arc<dyn RuntimeExecutor>,
    /// The conductor's OAuth session store, when the lane was wired with one. `Some` is what
    /// makes the browser login routes work; without it they refuse with a named error, and the
    /// paste-a-token path keeps working exactly as before.
    oauth_sessions: Option<Arc<mr_core::oauth::session::OAuthSessions>>,
    /// The vault handle, for writing the grant the login mints. `None` keeps the login routes
    /// disabled; the resolver already carries its own handle for reads.
    vault: Option<Arc<tokio::sync::Mutex<mr_core::secret::Vault>>>,
    /// The session id a started login is waiting under. One at a time: starting a new login
    /// supersedes the previous one (its attempt expires on its own).
    pending_login: Arc<tokio::sync::Mutex<Option<String>>>,
}

impl std::fmt::Debug for ColabState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Deliberately no credential material and no job contents: this type is printed by
        // tracing spans, and the registry may carry script text.
        f.debug_struct("ColabState")
            .field("credential_id", &self.credential_id)
            .finish_non_exhaustive()
    }
}

impl Default for ColabState {
    fn default() -> Self {
        Self::new()
    }
}

impl ColabState {
    /// The default state: no credential source wired, no jobs, no executor.
    pub fn new() -> Self {
        Self {
            resolver: Arc::new(NoCredentialResolver),
            credential_id: COLAB_CREDENTIAL_ID.to_owned(),
            jobs: Arc::new(tokio::sync::RwLock::new(BTreeMap::new())),
            executor: Arc::new(NullRuntimeExecutor),
            oauth_sessions: None,
            vault: None,
            pending_login: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Inject the credential source. This is the wiring step the module cannot guess.
    pub fn with_resolver(mut self, resolver: Arc<dyn CredentialResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Convenience constructor for the vault-backed resolver over the documented grant document.
    pub fn with_vault_resolver(vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>) -> Self {
        Self::new().with_resolver(Arc::new(VaultCredentialResolver::new(vault)))
    }

    /// Name a different vault id for the grant, for deployments that keep more than one.
    pub fn with_credential_id(mut self, credential_id: String) -> Self {
        self.credential_id = credential_id;
        self
    }

    /// Swap the executor (tests stub Jupyter here; production uses the real client).
    pub fn with_executor(mut self, executor: Arc<dyn RuntimeExecutor>) -> Self {
        self.executor = executor;
        self
    }

    /// Wire the OAuth session store and the vault handle in, enabling the browser login routes.
    ///
    /// The login needs both: the sessions own the loopback listener and the PKCE attempt, and
    /// the vault is where the minted grant lands. Either missing leaves the routes refusing
    /// with a named error instead of half-working.
    pub fn with_login(
        mut self,
        oauth_sessions: Arc<mr_core::oauth::session::OAuthSessions>,
        vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    ) -> Self {
        self.oauth_sessions = Some(oauth_sessions);
        self.vault = Some(vault);
        self
    }

    /// Overwrite the vault document with a fresh grant, replacing whatever was there. The id
    /// is the lane's fixed credential id, so the value it holds can only be a previous grant —
    /// this is the rotation path.
    pub(crate) async fn store_grant(
        &self,
        document: &ColabGrantDocument,
    ) -> Result<(), ColabError> {
        let Some(vault) = self.vault.as_ref() else {
            return Err(ColabError::NoCredential(
                "the Colab lane was not wired with a vault; the login cannot store its grant"
                    .to_owned(),
            ));
        };
        let serialized = serde_json::to_string(document).map_err(|e| {
            ColabError::CredentialRead(format!("the grant document could not be serialised: {e}"))
        })?;
        let mut vault = vault.lock().await;
        vault
            .put_and_flush(&self.credential_id, &serialized)
            .map_err(|e| {
                ColabError::CredentialRead(format!(
                    "the OAuth grant could not be written to the vault: {e}"
                ))
            })?;
        Ok(())
    }
}
// ---------------------------------------------------------------------------
// Wire types — the Google surface
// ---------------------------------------------------------------------------

/// A runtime request body, matching the documented `Runtime` envelope:
/// `{"runtimeSpec": {"key": {"variant": ..., "accelerator": ..., "shape": ...}}}`.
///
/// The variant/accelerator/shape strings are the Google spellings; `serialize_runtime_spec`
/// is what turns them into the exact nested document, and [`parse_runtime_spec`] is what turns
/// a discovered `RuntimeSpec` back into one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRuntimeRequest {
    /// The runtime spec key (Google's `RuntimeSpec.key`): the discovered spec's name, such as
    /// the id `GET /v1beta/runtimespecs` returns. Required, and quoted verbatim into the body.
    pub key: String,
    /// One of `VARIANT_GPU` / `VARIANT_CPU` / `VARIANT_TPU`. Required.
    pub variant: String,
    /// One of the discovered accelerator ids (`T4`, `L4`, `A100`, `NONE`, ...). Required.
    pub accelerator: String,
    /// One of `SHAPE_STANDARD` / `SHAPE_HIGHMEM`. Required.
    pub shape: String,
}

/// The spec a discovered `RuntimeSpec` carries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeSpec {
    /// The spec's key, as discovered.
    pub key: String,
    /// `VARIANT_GPU` / `VARIANT_CPU` / `VARIANT_TPU`.
    pub variant: String,
    /// The accelerator id (`T4`, `L4`, `A100`, `NONE`, ...), discovered rather than hardcoded.
    pub accelerator: String,
    /// `SHAPE_STANDARD` / `SHAPE_HIGHMEM`.
    pub shape: String,
}

impl RuntimeSpec {
    /// The request body this spec produces, byte-for-byte the documented envelope.
    pub fn to_request(&self) -> CreateRuntimeRequest {
        CreateRuntimeRequest {
            key: self.key.clone(),
            variant: self.variant.clone(),
            accelerator: self.accelerator.clone(),
            shape: self.shape.clone(),
        }
    }
}

/// Build the exact `Runtime` request body a create call sends.
///
/// The nesting is the contract: `{"runtimeSpec": {"key": {"variant", "accelerator", "shape"}}}`.
/// This is the one place the shape is written, so the test that pins it pins this function.
pub fn serialize_runtime_spec(spec: &CreateRuntimeRequest) -> Value {
    json!({
        "runtimeSpec": {
            "key": {
                "variant": spec.variant,
                "accelerator": spec.accelerator,
                "shape": spec.shape,
            }
        }
    })
}

/// Parse a discovered `RuntimeSpec` resource from `GET /v1beta/runtimespecs`.
///
/// The resource nests the same way the create body does — `{"name": …, "spec": {"key": {…}}}` —
/// and this function is deliberately forgiving about which level the key sits at, because the
/// discovery surface has been observed both ways; it records what it found rather than guessing.
pub fn parse_runtime_spec(resource: &Value) -> Option<RuntimeSpec> {
    let name = resource
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let spec = resource.get("spec").unwrap_or(resource);
    let key = spec.get("key")?;
    let variant = key.get("variant")?.as_str()?.to_owned();
    let accelerator = key.get("accelerator")?.as_str()?.to_owned();
    let shape = key.get("shape")?.as_str()?.to_owned();
    let key_name = key
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let key = if !name.is_empty() {
        name
    } else if !key_name.is_empty() {
        key_name
    } else {
        return None;
    };
    Some(RuntimeSpec {
        key,
        variant,
        accelerator,
        shape,
    })
}

/// Parse the whole `GET /v1beta/runtimespecs` response.
pub fn parse_runtime_specs(payload: &Value) -> Vec<RuntimeSpec> {
    payload
        .get("runtimeSpecs")
        .and_then(Value::as_array)
        .map(|specs| specs.iter().filter_map(parse_runtime_spec).collect())
        .unwrap_or_default()
}

/// A runtime as this module summarizes it. `connectionInfo` is **never** echoed to the panel:
/// its `proxyToken` is a bearer credential, and the redaction rule that keeps provider keys out
/// of API responses applies to it too.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSummary {
    /// Google's resource name, e.g. `runtimes/abc123`.
    pub name: String,
    /// The id part of the name.
    pub id: String,
    /// `ACTIVE`, `PROVISIONING`, `INACTIVE`, ... — Google's spelling, verbatim.
    pub state: String,
    /// The discovered spec the runtime was created from, when the resource carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<RuntimeSpec>,
    /// Whether `connectionInfo` is present at all (boolean only — the contents stay local).
    pub connected: bool,
}

/// Summarize one runtime resource, dropping everything a panel has no business receiving.
pub fn summarize_runtime(resource: &Value) -> Option<RuntimeSummary> {
    let name = resource.get("name")?.as_str()?.to_owned();
    let id = name.rsplit('/').next().unwrap_or(&name).to_owned();
    let state = resource
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("STATE_UNSPECIFIED")
        .to_owned();
    // A runtime resource echoes the runtimeSpec it was created from. Unlike a catalog entry it
    // names no spec key (the create body does not carry one), so the variant/accelerator/shape
    // are read directly and the key is whatever name the resource itself carries.
    let spec = resource.get("runtimeSpec").and_then(|spec| {
        let key = spec.get("key")?;
        Some(RuntimeSpec {
            key: key
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            variant: key.get("variant")?.as_str()?.to_owned(),
            accelerator: key.get("accelerator")?.as_str()?.to_owned(),
            shape: key.get("shape")?.as_str()?.to_owned(),
        })
    });
    let connected = resource.get("connectionInfo").is_some();
    Some(RuntimeSummary {
        name,
        id,
        state,
        spec,
        connected,
    })
}

/// `connectionInfo` as the module uses it, held in memory only.
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// The Jupyter base URL, from `connectionInfo.url`.
    pub url: String,
    /// The proxy token, from `connectionInfo.proxyToken` (documented header:
    /// `X-Colab-Runtime-Proxy-Token`). A bearer credential; never logged, never serialized.
    pub proxy_token: String,
    /// `connectionInfo.expireTime`, RFC 3339.
    pub expire_time: Option<String>,
}

impl ConnectionInfo {
    /// Extract the connection from a runtime resource, if it is connected.
    pub fn from_runtime(resource: &Value) -> Option<Self> {
        let info = resource.get("connectionInfo")?;
        let url = info.get("url")?.as_str()?.to_owned();
        let proxy_token = info
            .get("proxyToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let expire_time = info
            .get("expireTime")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Self {
            url,
            proxy_token,
            expire_time,
        })
    }

    /// Whether `expireTime` has passed, when one is present.
    ///
    /// `time` is already a dependency (parsing + formatting), so an unparseable timestamp
    /// reports *unknown* rather than a guess.
    pub fn expired(&self) -> Option<bool> {
        let raw = self.expire_time.as_deref()?;
        let when = time::OffsetDateTime::parse(raw, &Rfc3339).ok()?;
        let now = time::OffsetDateTime::now_utc();
        Some(when <= now)
    }

    /// The Jupyter request headers every runtime call must carry.
    pub fn jupyter_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("X-Colab-Runtime-Proxy-Token", self.proxy_token.clone()),
            ("Authorization", format!("Bearer {}", self.proxy_token)),
        ]
    }
}

// ---------------------------------------------------------------------------
// Wire types — the local job layer
// ---------------------------------------------------------------------------

/// The request a session-start accepts. `serving` is absent by construction: it is refused at
/// [`SERVING_REFUSAL_REASON`] before the registry is ever consulted.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionRequest {
    /// `finetune` or `custom`.
    pub workload: WorkloadKind,
    /// The Google runtime resource name (`runtimes/...`) to run on. Must exist and be connected;
    /// this module never creates one to satisfy a request.
    pub runtime: String,
    /// For `custom`: the script body, UTF-8. Required.
    #[serde(default)]
    pub script: Option<String>,
    /// For `custom`: the script as base64 (binary scripts). Alternative to `script`.
    #[serde(default)]
    pub script_base64: Option<String>,
    /// File paths the job should fetch when the kernel goes idle, relative to the runtime's home.
    #[serde(default)]
    pub output_paths: Vec<String>,
    /// Runtime identifier required for `finetune` (which fine-tune recipe produced the script).
    #[serde(default)]
    pub finetune_id: Option<String>,
    /// The workload's display name, for the registry and logs.
    #[serde(default)]
    pub label: Option<String>,
}

/// One event in a job's log. `ts` is epoch millis; `detail` is free-form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub ts: i64,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A job's record, as the registry holds it and the API returns it.
///
/// The script body is **not** here — it rides in the executor's closure, not in state, so a
/// `Debug` of the registry or a serialized record can never print it.
#[derive(Debug, Clone, Serialize)]
pub struct JobRecord {
    pub id: String,
    pub workload: WorkloadKind,
    /// The Google runtime resource name the job was started on.
    pub runtime: String,
    /// `queued` → `uploading` → `executing` → `fetching` → `completed` / `failed`.
    pub state: String,
    /// Kernel id, once the executor started one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_id: Option<String>,
    /// Paths this job will fetch.
    pub output_paths: Vec<String>,
    /// Where the outputs land, once fetched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Value>,
    /// The failure sentence, when `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The event log, oldest first.
    pub events: Vec<JobEvent>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl JobRecord {
    fn now_millis() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default()
    }

    fn new(id: String, workload: WorkloadKind, runtime: String, output_paths: Vec<String>) -> Self {
        let ts = Self::now_millis();
        Self {
            id,
            workload,
            runtime,
            state: "queued".to_owned(),
            kernel_id: None,
            output_paths,
            outputs: None,
            error: None,
            events: vec![JobEvent {
                ts,
                state: "queued".to_owned(),
                detail: None,
            }],
            created_at: ts,
            updated_at: ts,
        }
    }

    fn transition(&mut self, state: &str, detail: Option<String>) {
        let ts = Self::now_millis();
        self.state = state.to_owned();
        // Detail travels on progress transitions too (uploading carries the remote path); only a
        // failure makes it *the* error.
        if state == "failed" {
            self.error = detail.clone();
        }
        self.updated_at = ts;
        self.events.push(JobEvent {
            ts,
            state: state.to_owned(),
            detail,
        });
    }
}

/// Whether a state string is terminal.
fn is_terminal(state: &str) -> bool {
    state == "completed" || state == "failed"
}

// ---------------------------------------------------------------------------
// The executor seam
// ---------------------------------------------------------------------------

/// The connection a job runs through, resolved per request.
///
/// The routes resolve the runtime's `connectionInfo` themselves (it is the same upstream call a
/// `GET /runtimes/{id}` makes) and hand it to the executor, so the executor never speaks to
/// `colaboratory.googleapis.com` — only to the Jupyter server behind the proxy token.
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub connection: ConnectionInfo,
    /// The Google runtime resource name, for the record.
    pub runtime: String,
}

/// The Jupyter steps a job performs, in order.
///
/// Every method maps onto a documented Jupyter Server mechanism:
///
/// * [`RuntimeExecutor::start_kernel`] — `POST /api/kernels` with `{"name": "python3"}`;
/// * [`RuntimeExecutor::upload_script`] — `PUT /api/contents/{path}`, chunked
///   (`chunk` / `chunkIdx` / `moreChunks`, base64), each chunk at most [`MAX_CHUNK_BYTES`];
/// * [`RuntimeExecutor::execute`] — the documented `execute_request` kernel message on the
///   `/api/kernels/{kernel_id}/channels` WebSocket, answered by `status: idle` on IOPub;
/// * [`RuntimeExecutor::fetch_file`] — `GET {url}/files/{path}`.
///
/// The production implementation lives behind this trait because it needs a WebSocket client,
/// which this crate deliberately does not depend on; the stub keeps the contract testable.
#[async_trait::async_trait]
pub trait RuntimeExecutor: Send + Sync {
    /// Start a kernel. Returns the kernel id.
    async fn start_kernel(&self, ctx: &SessionContext) -> Result<String, ColabError>;
    /// Upload a script, chunked. Returns the remote path it landed at.
    async fn upload_script(
        &self,
        ctx: &SessionContext,
        remote_path: &str,
        script: &str,
    ) -> Result<(), ColabError>;
    /// Execute the script and wait for the kernel to go idle.
    async fn execute(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError>;
    /// Fetch one output file. Returns the raw bytes.
    async fn fetch_file(&self, ctx: &SessionContext, path: &str) -> Result<Vec<u8>, ColabError>;
    /// Best-effort kernel teardown for a forgotten job.
    async fn delete_kernel(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError>;
}

/// The default executor: refuses, because there is no WebSocket client in this crate.
///
/// Wiring a real one is part of the same decision as the router merge — the trait is the
/// contract, the stub keeps the lane honest until that decision lands.
pub struct NullRuntimeExecutor;

#[async_trait::async_trait]
impl RuntimeExecutor for NullRuntimeExecutor {
    async fn start_kernel(&self, _ctx: &SessionContext) -> Result<String, ColabError> {
        Err(ColabError::Internal(
            "no runtime executor is wired into this build; the Jupyter session layer needs a WebSocket client that is not a dependency yet".to_owned(),
        ))
    }

    async fn upload_script(
        &self,
        _ctx: &SessionContext,
        _remote_path: &str,
        _script: &str,
    ) -> Result<(), ColabError> {
        Err(ColabError::Internal(
            "no runtime executor is wired into this build".to_owned(),
        ))
    }

    async fn execute(&self, _ctx: &SessionContext, _kernel_id: &str) -> Result<(), ColabError> {
        Err(ColabError::Internal(
            "no runtime executor is wired into this build".to_owned(),
        ))
    }

    async fn fetch_file(&self, _ctx: &SessionContext, _path: &str) -> Result<Vec<u8>, ColabError> {
        Err(ColabError::Internal(
            "no runtime executor is wired into this build".to_owned(),
        ))
    }

    async fn delete_kernel(
        &self,
        _ctx: &SessionContext,
        _kernel_id: &str,
    ) -> Result<(), ColabError> {
        Err(ColabError::Internal(
            "no runtime executor is wired into this build".to_owned(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Request validation
// ---------------------------------------------------------------------------

/// The workload job payloads this module accepts, with the field requirements the API enforces.
///
/// Returns the script text (decoded from base64 when it arrived that way) and the validated
/// output paths, or a [`ColabError::Bad`] that names the field that was wrong.
pub fn validate_session_request(
    req: &CreateSessionRequest,
) -> Result<(String, Vec<String>), ColabError> {
    let script = match req.workload {
        WorkloadKind::Finetune => {
            let id = req
                .finetune_id
                .as_deref()
                .ok_or_else(|| ColabError::Bad("finetune requires `finetune_id`".to_owned()))?;
            if id.trim().is_empty() {
                return Err(ColabError::Bad("finetune_id must not be empty".to_owned()));
            }
            // A finetune's script is produced from the recipe; the request does not carry one.
            format!("# finetune:{id}\n")
        }
        WorkloadKind::Custom => {
            if let Some(script) = &req.script {
                if script.trim().is_empty() {
                    return Err(ColabError::Bad("script must not be empty".to_owned()));
                }
                script.clone()
            } else if let Some(encoded) = &req.script_base64 {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|e| {
                        ColabError::Bad(format!("script_base64 is not valid base64: {e}"))
                    })?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    ColabError::Bad("script_base64 does not decode to UTF-8".to_owned())
                })?;
                if text.trim().is_empty() {
                    return Err(ColabError::Bad(
                        "script_base64 must not be empty".to_owned(),
                    ));
                }
                text
            } else {
                return Err(ColabError::Bad(
                    "custom requires `script` (UTF-8) or `script_base64`".to_owned(),
                ));
            }
        }
    };
    if req.output_paths.len() > 32 {
        return Err(ColabError::Bad(
            "output_paths is capped at 32 entries".to_owned(),
        ));
    }
    for path in &req.output_paths {
        // The Jupyter path is always relative to the server root; an absolute path or a parent
        // traversal is either a mistake or an attempt to read outside the runtime's files.
        if path.starts_with('/') || path.split('/').any(|seg| seg == "..") {
            return Err(ColabError::Bad(format!(
                "output_paths entries must be relative to the runtime home, not `{path}`"
            )));
        }
        if path.trim().is_empty() {
            return Err(ColabError::Bad(
                "output_paths entries must not be empty".to_owned(),
            ));
        }
    }
    Ok((script, req.output_paths.clone()))
}

/// The upstream paths a runtime id is turned into. Kept in one function so the v1beta/v1 split is
/// visible in one place.
pub fn runtime_path(id: &str) -> String {
    format!("{COLAB_API_ROOT}/v1beta/runtimes/{id}")
}

/// The operations path — `v1`, not `v1beta`.
pub fn operation_path(name: &str) -> String {
    format!("{COLAB_API_ROOT}/v1/operations/{name}")
}
// ---------------------------------------------------------------------------
// The Google HTTP client
// ---------------------------------------------------------------------------

/// One upstream call to `colaboratory.googleapis.com`, built from the resolved grant.
struct ColabRequest {
    method: &'static str,
    path: String,
    query: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ColabRequest {
    fn get(path: String) -> Self {
        Self {
            method: "GET",
            path,
            query: Vec::new(),
            body: Vec::new(),
        }
    }

    fn build(
        &self,
        grant: &OAuthGrant,
    ) -> Result<http::Request<http_body_util::Full<bytes::Bytes>>, ColabError> {
        let mut url = self.path.clone();
        if !self.query.is_empty() {
            let pairs: Vec<String> = self
                .query
                .iter()
                .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
                .collect();
            url.push('?');
            url.push_str(&pairs.join("&"));
        }
        http::Request::builder()
            .method(self.method)
            .uri(&url)
            .header("authorization", format!("Bearer {}", grant.access_token))
            // Google's consumer Colab API refuses a user credential with no quota project
            // ("requires a quota project, which is not set by default"). Google's own colab-cli
            // pins Colab's project id on every call for exactly this reason
            // (googlecolab/google-colab-cli AGENTS.md item 18), so the lane does the same.
            .header("x-goog-user-project", grant.quota_project.clone())
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                self.body.clone(),
            )))
            .map_err(|e| ColabError::Internal(format!("cannot build the upstream request: {e}")))
    }
}

/// Run one upstream call and decode the JSON body. Errors carry the upstream status and body;
/// the Authorization header is never part of any message.
async fn call_google(
    request: http::Request<http_body_util::Full<bytes::Bytes>>,
) -> ColabResult<Value> {
    let client = sync_client().map_err(ColabError::Internal)?;
    let response = match tokio::time::timeout(UPSTREAM_TIMEOUT, client.request(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            return Err(ColabError::Upstream(
                0,
                format!("the connection failed: {e}"),
            ))
        }
        Err(_) => {
            return Err(ColabError::Timeout(format!(
                "Colab did not answer within {}s",
                UPSTREAM_TIMEOUT.as_secs()
            )))
        }
    };
    let status = response.status();
    let collected =
        match tokio::time::timeout(UPSTREAM_TIMEOUT, response.into_body().collect()).await {
            Ok(Ok(collected)) => collected,
            Ok(Err(e)) => {
                return Err(ColabError::Upstream(
                    0,
                    format!("reading the response failed: {e}"),
                ))
            }
            Err(_) => {
                return Err(ColabError::Timeout(
                    "the response body did not finish within the timeout".to_owned(),
                ))
            }
        };
    let bytes = collected.to_bytes();
    if bytes.len() > MAX_BODY_BYTES {
        return Err(ColabError::Upstream(
            0,
            "the response is unreasonably large".to_owned(),
        ));
    }
    let body = String::from_utf8_lossy(&bytes).to_string();
    if !status.is_success() {
        // The documented error shape is a Google `error` object; carry its message verbatim.
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                if body.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status}: {body}")
                }
            });
        return Err(ColabError::Upstream(status.as_u16(), message));
    }
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|e| {
        ColabError::Upstream(status.as_u16(), format!("the response is not JSON: {e}"))
    })
}

/// Resolve the grant once, mapping a resolver failure onto the wire.
async fn resolve_grant(state: &ColabState, write: bool) -> ColabResult<OAuthGrant> {
    state.resolver.resolve(write).await
}

// ---------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------

/// The lane's router. Not merged anywhere yet — see the module docs for the injection pattern.
///
/// The state is taken explicitly (rather than read from `AppState`) because the credential
/// source is not settled; how `routes(state.colab)` composes with `api::guarded_router` is the
/// wiring step's decision, not this module's.
pub fn routes(state: ColabState) -> Router<AppState> {
    Router::new()
        .route("/api/gpu/lanes/colab", get(status))
        .route("/api/gpu/lanes/colab/specs", get(specs))
        .route(
            "/api/gpu/lanes/colab/runtimes",
            get(list_runtimes).post(create_runtime),
        )
        .route(
            "/api/gpu/lanes/colab/runtimes/{id}",
            get(get_runtime).delete(delete_runtime),
        )
        .route("/api/gpu/lanes/colab/subscription", get(subscription))
        .route("/api/gpu/lanes/colab/operations/{name}", get(operation))
        .route(
            "/api/gpu/lanes/colab/operations/{name}/wait",
            get(operation_wait),
        )
        .route(
            "/api/gpu/lanes/colab/sessions",
            get(list_sessions).post(create_session),
        )
        .route(
            "/api/gpu/lanes/colab/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/api/gpu/lanes/colab/sessions/{id}/wait", get(wait_session))
        .route(
            "/api/gpu/lanes/colab/serving",
            get(serving_facts).post(serving_refusal),
        )
        .route(
            "/api/gpu/lanes/colab/login",
            post(login_start).delete(login_cancel),
        )
        .route("/api/gpu/lanes/colab/login/complete", post(login_complete))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Handlers — Google surface
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Handlers — browser login
// ---------------------------------------------------------------------------

/// The provider id every Colab login session is bound to.
///
/// The session store keys attempts by provider id; the Colab lane has no provider record, so
/// the lane's own stable name stands in. Binding is still enforced: a completion naming a
/// different id finds no session, exactly as it would for a real provider.
const COLAB_LOGIN_PROVIDER: &str = "colab-lane";

/// `POST /api/gpu/lanes/colab/login` — start a browser sign-in.
///
/// Binds a loopback listener, returns the Google authorization URL, and keeps the attempt in
/// the session store under a session id. The browser lands back on the listener; the completion
/// call below then exchanges the code and stores the grant. Nothing here is a secret: the URL
/// carries only the public client id and the PKCE challenge.
async fn login_start(State(state): State<ColabState>) -> Result<Json<Value>, ColabErrorResponse> {
    let Some(sessions) = state.oauth_sessions.as_ref() else {
        return Err(ColabError::NoCredential(
            "the Colab lane was not wired for browser login on this deployment; paste a grant with the Add account window instead"
                .to_owned(),
        )
        .into());
    };
    let colab_platform =
        mr_core::oauth::platform("colab").expect("the colab platform is registered");
    let (session_id, authorization_url) = sessions
        .start_browser(colab_platform, COLAB_LOGIN_PROVIDER.to_owned())
        .await
        .map_err(|message| ColabErrorResponse(ColabError::CredentialRead(message)))?;
    *state.pending_login.lock().await = Some(session_id.clone());
    Ok(Json(json!({
        "session_id": session_id,
        "authorization_url": authorization_url,
    })))
}

/// `DELETE /api/gpu/lanes/colab/login` — abandon a pending sign-in.
///
/// The session store retires the attempt and frees its loopback port; nothing is stored.
async fn login_cancel(State(state): State<ColabState>) -> Result<Json<Value>, ColabErrorResponse> {
    let Some(sessions) = state.oauth_sessions.as_ref() else {
        return Ok(Json(json!({"cancelled": false})));
    };
    let session_id = state.pending_login.lock().await.take();
    if let Some(session_id) = session_id {
        // Acknowledging retires the attempt and frees its listener; a session that already
        // finished or expired answers with an error, which is fine — the goal is only that
        // nothing is left waiting.
        let _ = sessions
            .acknowledge(&session_id, COLAB_LOGIN_PROVIDER)
            .await;
    }
    Ok(Json(json!({"cancelled": true})))
}

/// `POST /api/gpu/lanes/colab/login/complete` — finish the sign-in and store the grant.
///
/// Blocks until the browser comes back (or the attempt expires), exchanges the code through the
/// platform, resolves the account identity, and writes the grant document to the lane's vault
/// id. The answer carries the lane's own verdict — the same shape `GET /api/gpu/lanes/colab`
/// reports — and never a token.
async fn login_complete(
    State(state): State<ColabState>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let Some(sessions) = state.oauth_sessions.as_ref() else {
        return Err(ColabError::NoCredential(
            "the Colab lane was not wired for browser login on this deployment; paste a grant with the Add account window instead"
                .to_owned(),
        )
        .into());
    };
    // The body names the attempt when the caller knows it. Naming it is what keeps a completion
    // from being answered by a different attempt: two windows, or a retried request, would
    // otherwise race for whichever session happens to be pending, and the loser's browser
    // callback would land on a port nobody is waiting on any more.
    let named = body
        .as_ref()
        .and_then(|Json(value)| value.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let session_id = match named {
        Some(id) => id,
        None => state.pending_login.lock().await.clone().ok_or_else(|| {
            ColabErrorResponse(ColabError::NoCredential(
                "no Colab sign-in is waiting; start one with POST /api/gpu/lanes/colab/login first"
                    .to_owned(),
            ))
        })?,
    };
    let (tokens, identity) = sessions
        .finish_browser(&session_id, COLAB_LOGIN_PROVIDER)
        .await
        .map_err(|message| ColabErrorResponse(ColabError::CredentialRead(message)))?;
    // Clear the slot only when it still names this attempt; a newer sign-in that started while
    // this one was in flight must keep its own id.
    {
        let mut pending = state.pending_login.lock().await;
        if pending.as_deref() == Some(session_id.as_str()) {
            *pending = None;
        }
    }
    // The published client identity the exchange used; the refresh path needs both fields.
    let document = ColabGrantDocument {
        client_id: Some(mr_core::published::COLAB_CLI_CLIENT_ID.to_owned()),
        client_secret: Some(mr_core::published::COLAB_CLI_CLIENT_SECRET.to_owned()),
        refresh_token: tokens.refresh_token.clone(),
        access_token: Some(tokens.access_token.clone()),
        expires_at: Some(tokens.expires_at.0),
        scopes: tokens.scopes.clone(),
        // The login cannot know the operator's Cloud project; it records Google's published
        // colab-cli project, which is what the header falls back to anyway. Setting the field
        // explicitly makes it discoverable in the stored grant and editable in place.
        quota_project: Some(COLAB_QUOTA_PROJECT.to_owned()),
    };
    state.store_grant(&document).await?;
    sessions
        .acknowledge(COLAB_LOGIN_PROVIDER, COLAB_LOGIN_PROVIDER)
        .await
        .map_err(|message| ColabErrorResponse(ColabError::CredentialRead(message)))?;
    let lane = lane_oauth_state(&state).await;
    Ok(Json(json!({
        "account": {
            "id": identity.id,
            "label": identity.label,
            "email": identity.email,
        },
        "lane": lane,
    })))
}

/// The error shape the login handlers answer with: the lane's own error codes, mapped onto the
/// HTTP statuses every other route here uses.
struct ColabErrorResponse(ColabError);

impl From<ColabError> for ColabErrorResponse {
    fn from(value: ColabError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ColabErrorResponse {
    fn into_response(self) -> Response {
        let status = self.0.status();
        let code = self.0.code();
        let body = error_body(code, self.0.to_string(), Vec::new());
        (status, Json(body)).into_response()
    }
}

/// `GET /api/gpu/lanes/colab` — what this lane can do right now, and what it needs.
///
/// Answers from local state only: no Google call, no credential requirement, so a UI can render
/// the lane before the operator has configured anything.
async fn status(State(state): State<ColabState>) -> Json<Value> {
    // The same helper the credential write answers with, so the status route and the write
    // path can never disagree about whether this lane is ready.
    let credential = lane_oauth_state(&state).await;
    let job_count = state.jobs.read().await.len();
    Json(json!({
        "lane": "colab",
        "provider": "google-colab-consumer",
        "oauth": credential,
        "billing": {
            "model": "colab_compute_units",
            "compute_units_remaining": "unknown",
            "note": "consumer runtimes bill Colab compute units, not Cloud; this API exposes no read of the remaining balance",
        },
        "capabilities": {
            "runtime_discovery": true,
            "runtime_create": true,
            "runtime_delete": true,
            "job_finetune": true,
            "job_custom": true,
            "serving": false,
        },
        "workloads": WorkloadKind::ALL,
        "jobs": { "active": job_count },
    }))
}

/// `GET /api/gpu/lanes/colab/specs` — the discovered, eligible runtime specs.
///
/// Discovered, never hardcoded: whatever `GET /v1beta/runtimespecs` lists is what the panel
/// offers. Without a credential the call answers 503 `colab_oauth_unavailable`.
async fn specs(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/runtimespecs"));
    let payload = call_google(request.build(&grant)?).await?;
    let specs = parse_runtime_specs(&payload);
    Ok(Json(json!({ "specs": specs })))
}

/// `GET /api/gpu/lanes/colab/runtimes` — the account's runtimes, summarized.
///
/// `connectionInfo` is reduced to a boolean; the proxy token never reaches a response.
async fn list_runtimes(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/runtimes"));
    let payload = call_google(request.build(&grant)?).await?;
    let runtimes: Vec<RuntimeSummary> = payload
        .get("runtimes")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(summarize_runtime).collect())
        .unwrap_or_default();
    Ok(Json(json!({ "runtimes": runtimes })))
}

/// `POST /api/gpu/lanes/colab/runtimes` — create a runtime. **Cost-incurring**: this is the call
/// that starts Colab compute-unit billing, and it runs only because an operator asked.
///
/// The `requestId` is a fresh UUID4, exactly as the API documents, so a retried request is
/// deduplicated upstream rather than double-billed. The response is a long-running Operation,
/// returned verbatim: the caller polls it with the operations routes.
async fn create_runtime(
    State(state): State<ColabState>,
    JsonBody(body): JsonBody,
) -> ColabResult<Json<Value>> {
    let spec: CreateRuntimeRequest = serde_json::from_value(body).map_err(|e| {
        ColabError::Bad(format!(
            "the create body must be a runtime spec request (key, variant, accelerator, shape): {e}"
        ))
    })?;
    let grant = resolve_grant(&state, true).await?;
    let body_bytes = serde_json::to_vec(&serialize_runtime_spec(&spec))
        .map_err(|e| ColabError::Internal(format!("cannot serialize the runtime body: {e}")))?;
    let request = ColabRequest {
        method: "POST",
        path: format!("{COLAB_API_ROOT}/v1beta/runtimes"),
        query: vec![("requestId".to_owned(), Uuid::new_v4().to_string())],
        body: body_bytes,
    };
    let payload = call_google(request.build(&grant)?).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/runtimes/{id}` — one runtime, summarized.
async fn get_runtime(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let request = ColabRequest::get(runtime_path(&id));
    let payload = call_google(request.build(&grant)?).await?;
    let summary = summarize_runtime(&payload).ok_or_else(|| {
        ColabError::Upstream(200, "the runtime resource carries no name".to_owned())
    })?;
    Ok(Json(serde_json::to_value(summary).unwrap_or(Value::Null)))
}

/// `DELETE /api/gpu/lanes/colab/runtimes/{id}` — delete a runtime. **Cost-relevant**: it stops
/// billing only because the operator asked; the LRO response is returned verbatim.
async fn delete_runtime(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, true).await?;
    let request = ColabRequest {
        method: "DELETE",
        path: runtime_path(&id),
        query: vec![("requestId".to_owned(), Uuid::new_v4().to_string())],
        body: Vec::new(),
    };
    let payload = call_google(request.build(&grant)?).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/subscription` — the account's subscription, verbatim.
///
/// This is the closest the documented API comes to a billing read; it does **not** expose
/// remaining compute units, and the module does not pretend otherwise.
async fn subscription(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/subscription"));
    let payload = call_google(request.build(&grant)?).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/operations/{name}` — one LRO, verbatim (`v1`, not `v1beta`).
///
/// `name` is Google's operation name including its `operations/` prefix; a slash inside it
/// must be percent-encoded in the request to this lane.
async fn operation(
    State(state): State<ColabState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let request = ColabRequest::get(operation_path(&name));
    let payload = call_google(request.build(&grant)?).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/operations/{name}/wait` — long-poll an LRO.
///
/// The `timeout` query parameter is forwarded to the documented `:wait` suffix, bounded to
/// `1s`..=`30s` so a caller cannot hold a conductor worker forever; the default is the API's
/// own `3s`.
async fn operation_wait(
    State(state): State<ColabState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ColabResult<Json<Value>> {
    let grant = resolve_grant(&state, false).await?;
    let timeout = params
        .get("timeout")
        .cloned()
        .unwrap_or_else(|| "3s".to_owned());
    let requested = humantime::parse_duration(&timeout)
        .ok()
        .map(|d| d.as_secs())
        .unwrap_or(3);
    let bounded = requested.clamp(1, 30);
    let request = ColabRequest {
        method: "GET",
        path: format!("{}:wait", operation_path(&name)),
        query: vec![("timeout".to_owned(), format!("{bounded}s"))],
        body: Vec::new(),
    };
    let payload = call_google(request.build(&grant)?).await?;
    Ok(Json(payload))
}

// ---------------------------------------------------------------------------
// Handlers — the session/job layer
// ---------------------------------------------------------------------------

/// `POST /api/gpu/lanes/colab/sessions` — start a `finetune`/`custom` job.
///
/// The runtime is resolved first (an explicit upstream read): a job can only start on a runtime
/// that already exists and is connected; nothing here creates one. The script upload, kernel
/// start and execution go through the executor seam; this handler owns the registry and the
/// state transitions. With the default [`NullRuntimeExecutor`] the job fails at the upload step
/// with a named internal error — the honest answer until a WebSocket client is wired.
async fn create_session(
    State(state): State<ColabState>,
    JsonBody(body): JsonBody,
) -> ColabResult<Json<Value>> {
    let request: CreateSessionRequest = serde_json::from_value(body).map_err(|e| {
        ColabError::Bad(format!(
            "the session body must carry workload, runtime, and (for custom) a script: {e}"
        ))
    })?;
    let (script, output_paths) = validate_session_request(&request)?;
    // The runtime must exist and be connected: an explicit read, no auto-creation.
    let runtime_value = fetch_runtime_resource(&state, &request.runtime).await?;
    let connection = ConnectionInfo::from_runtime(&runtime_value).ok_or_else(|| {
        ColabError::RuntimeNotConnected(format!(
            "runtime `{}` is not connected (no connectionInfo); start it before submitting a job",
            request.runtime
        ))
    })?;
    if connection.expired() == Some(true) {
        return Err(ColabError::RuntimeNotConnected(format!(
            "runtime `{}`'s connection token has expired; recreate the runtime",
            request.runtime
        )));
    }
    let id = Uuid::new_v4().to_string();
    let mut record = JobRecord::new(
        id.clone(),
        request.workload,
        request.runtime.clone(),
        output_paths,
    );
    let ctx = SessionContext {
        connection,
        runtime: request.runtime.clone(),
    };
    let remote_path = format!("manarouter_{}.py", &id[..8.min(id.len())]);
    let outcome = run_job(&state, &ctx, &mut record, &remote_path, &script).await;
    if let Err(e) = &outcome {
        record.transition("failed", Some(e.to_string()));
    }
    state.jobs.write().await.insert(id.clone(), record.clone());
    match outcome {
        Ok(()) => Ok(Json(serde_json::to_value(&record).unwrap_or(Value::Null))),
        Err(e) => Err(e),
    }
}

/// The job's steps, in order: upload → kernel → execute → fetch.
///
/// Split from the handler so the registry write happens exactly once per outcome.
async fn run_job(
    state: &ColabState,
    ctx: &SessionContext,
    record: &mut JobRecord,
    remote_path: &str,
    script: &str,
) -> ColabResult<()> {
    record.transition("uploading", Some(remote_path.to_owned()));
    state
        .executor
        .upload_script(ctx, remote_path, script)
        .await?;
    record.transition("executing", None);
    let kernel_id = state.executor.start_kernel(ctx).await?;
    record.kernel_id = Some(kernel_id.clone());
    state.executor.execute(ctx, &kernel_id).await?;
    record.transition("fetching", None);
    let mut outputs = serde_json::Map::new();
    for path in &record.output_paths {
        let bytes = state.executor.fetch_file(ctx, path).await.map_err(|e| {
            // A missing declared output is a failed job, not a silent skip.
            ColabError::Jupyter(format!("output {path}: {e}"))
        })?;
        outputs.insert(
            path.clone(),
            json!({ "size": bytes.len(), "encoding": "base64" }),
        );
    }
    record.outputs = Some(Value::Object(outputs));
    record.transition("completed", None);
    Ok(())
}

/// `GET /api/gpu/lanes/colab/sessions` — the local registry.
async fn list_sessions(State(state): State<ColabState>) -> Json<Value> {
    let jobs = state.jobs.read().await;
    let records: Vec<&JobRecord> = jobs.values().collect();
    Json(json!({ "jobs": records }))
}

/// `GET /api/gpu/lanes/colab/sessions/{id}` — one job with its event log.
async fn get_session(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let jobs = state.jobs.read().await;
    let record = jobs
        .get(&id)
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
    Ok(Json(serde_json::to_value(record).unwrap_or(Value::Null)))
}

/// `DELETE /api/gpu/lanes/colab/sessions/{id}` — forget a job, best-effort kernel interrupt.
async fn delete_session(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let removed = {
        let mut jobs = state.jobs.write().await;
        jobs.remove(&id)
    };
    let record = removed
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
    // Best-effort: the job is being forgotten either way, so a dead runtime or an expired token
    // only trims the response, never fails the delete.
    let mut interrupted = false;
    if let Some(kernel_id) = &record.kernel_id {
        if let Ok(runtime_value) = fetch_runtime_resource(&state, &record.runtime).await {
            if let Some(connection) = ConnectionInfo::from_runtime(&runtime_value) {
                let ctx = SessionContext {
                    connection,
                    runtime: record.runtime.clone(),
                };
                interrupted = state.executor.delete_kernel(&ctx, kernel_id).await.is_ok();
            }
        }
    }
    Ok(Json(
        json!({ "forgotten": id, "kernel_interrupted": interrupted }),
    ))
}

/// `GET /api/gpu/lanes/colab/sessions/{id}/wait` — report a job's terminal state.
///
/// The job layer runs synchronously inside `create_session`, so a job is terminal by the time
/// the registry holds it; this route exists so a caller that polled mid-flight (or a future
/// asynchronous executor) has the same shape as the operations long-poll. It waits; it never
/// executes.
async fn wait_session(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let jobs = state.jobs.read().await;
    let record = jobs
        .get(&id)
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
    if !is_terminal(&record.state) {
        let state_word = record.state.clone();
        return Err(ColabError::Internal(format!(
            "job `{id}` is still \"{state_word}\" but no executor is driving it; this route waits, it does not execute"
        )));
    }
    Ok(Json(serde_json::to_value(record).unwrap_or(Value::Null)))
}

/// `GET /api/gpu/lanes/colab/serving` — the serving facts.
async fn serving_facts() -> Json<Value> {
    Json(json!({
        "lane": "colab",
        "serving": {
            "supported": false,
            "reason": SERVING_REFUSAL_REASON,
            "explanation": SERVING_REFUSAL_EXPLANATION,
            "would_change_when": "a documented public ingress for API-created runtimes exists",
        },
    }))
}

/// `POST /api/gpu/lanes/colab/serving` — always refused, with the named reason.
async fn serving_refusal() -> ColabResult<Json<Value>> {
    Err(ColabError::ServingRefused)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Read one runtime resource through the documented `GET /v1beta/runtimes/{id}`.
///
/// Both the session-start path and the delete path need this; neither talks to Google any other
/// way for runtime state.
async fn fetch_runtime_resource(state: &ColabState, id: &str) -> ColabResult<Value> {
    let grant = resolve_grant(state, false).await?;
    let request = ColabRequest::get(runtime_path(id));
    call_google(request.build(&grant)?).await
}
// ---------------------------------------------------------------------------
// Tests — offline only: no Google call, no network, no real credential anywhere
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A resolver that answers with a fixed, obviously-fake grant; the offline stand-in for a
    /// wired credential source.
    struct FixedResolver {
        scopes: Vec<String>,
    }

    #[async_trait::async_trait]
    impl CredentialResolver for FixedResolver {
        async fn resolve(&self, _write: bool) -> Result<OAuthGrant, ColabError> {
            Ok(OAuthGrant {
                access_token: "test-access-token".to_owned(),
                scopes: self.scopes.clone(),
                can_refresh: false,
                quota_project: COLAB_QUOTA_PROJECT.to_owned(),
            })
        }
    }

    // --- the create body ---------------------------------------------------

    #[test]
    fn the_create_body_is_the_documented_nested_envelope() {
        let spec = CreateRuntimeRequest {
            key: "key-1".to_owned(),
            variant: "VARIANT_GPU".to_owned(),
            accelerator: "T4".to_owned(),
            shape: "SHAPE_STANDARD".to_owned(),
        };
        let body = serialize_runtime_spec(&spec);
        assert_eq!(
            body,
            json!({
                "runtimeSpec": {
                    "key": {
                        "variant": "VARIANT_GPU",
                        "accelerator": "T4",
                        "shape": "SHAPE_STANDARD",
                    }
                }
            })
        );
    }

    #[test]
    fn the_request_id_is_a_fresh_uuid4_every_time() {
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        assert_ne!(first, second);
        assert_eq!(Uuid::parse_str(&first).expect("uuid4").get_version_num(), 4);
        assert_eq!(
            Uuid::parse_str(&second).expect("uuid4").get_version_num(),
            4
        );
    }

    // --- discovery: specs are parsed, never hardcoded -----------------------

    #[test]
    fn specs_are_discovered_not_hardcoded() {
        let payload = json!({
            "runtimeSpecs": [
                {
                    "name": "specs/gpu-t4-standard",
                    "spec": { "key": { "variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD" } }
                },
                {
                    "name": "specs/cpu-highmem",
                    "spec": { "key": { "variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_HIGHMEM" } }
                }
            ]
        });
        let specs = parse_runtime_specs(&payload);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].key, "specs/gpu-t4-standard");
        assert_eq!(specs[0].variant, "VARIANT_GPU");
        assert_eq!(specs[0].accelerator, "T4");
        assert_eq!(specs[1].accelerator, "NONE");
        assert_eq!(specs[1].shape, "SHAPE_HIGHMEM");
        // Round trip: a discovered spec produces exactly the create body the API expects.
        let body = serialize_runtime_spec(&specs[0].to_request());
        assert_eq!(body["runtimeSpec"]["key"]["accelerator"], "T4");
        assert_eq!(body["runtimeSpec"]["key"]["shape"], "SHAPE_STANDARD");
    }

    #[test]
    fn an_accelerator_this_build_never_heard_of_still_passes_through() {
        // "Discovery, not hardcoding" also means an id invented after this build still reaches
        // the caller untouched rather than being filtered by a stale list.
        let payload = json!({
            "runtimeSpecs": [
                { "name": "specs/new-card", "spec": { "key": { "variant": "VARIANT_GPU", "accelerator": "SOMETHING_NEW", "shape": "SHAPE_STANDARD" } } }
            ]
        });
        let specs = parse_runtime_specs(&payload);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].accelerator, "SOMETHING_NEW");
    }

    #[test]
    fn a_resource_without_a_usable_key_is_dropped_not_guessed() {
        let payload =
            json!({ "runtimeSpecs": [ { "name": "specs/empty" }, { "unrelated": true } ] });
        assert!(parse_runtime_specs(&payload).is_empty());
        assert!(parse_runtime_spec(&json!({ "name": "x" })).is_none());
    }

    // --- runtime summaries keep the proxy token local ------------------------

    #[test]
    fn a_runtime_summary_never_carries_the_proxy_token() {
        let resource = json!({
            "name": "runtimes/abc123",
            "state": "ACTIVE",
            "runtimeSpec": { "key": { "variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD" } },
            "connectionInfo": {
                "url": "https://proxy.example",
                "proxyToken": "proxy-token-value",
                "expireTime": "2030-01-01T00:00:00Z"
            }
        });
        let summary = summarize_runtime(&resource).expect("a well-formed runtime");
        assert_eq!(summary.id, "abc123");
        assert_eq!(summary.state, "ACTIVE");
        assert!(summary.connected);
        assert_eq!(summary.spec.as_ref().expect("spec").accelerator, "T4");
        let wire = serde_json::to_value(&summary)
            .expect("serialize the summary")
            .to_string();
        assert!(
            !wire.contains("proxy-token-value"),
            "the proxy token reached the wire: {wire}"
        );
        assert!(
            !wire.contains("connectionInfo"),
            "connectionInfo reached the wire: {wire}"
        );
        assert!(
            !wire.contains("https://proxy.example"),
            "the runtime url reached the wire: {wire}"
        );
    }

    #[test]
    fn expire_time_parsing_answers_known_answers_only() {
        let base = ConnectionInfo {
            url: "https://proxy.example".to_owned(),
            proxy_token: "t".to_owned(),
            expire_time: None,
        };
        assert_eq!(
            base.expired(),
            None,
            "no expireTime means no claim either way"
        );
        let past = ConnectionInfo {
            expire_time: Some("2020-01-01T00:00:00Z".to_owned()),
            ..base.clone()
        };
        assert_eq!(past.expired(), Some(true));
        let future = ConnectionInfo {
            expire_time: Some("2099-01-01T00:00:00Z".to_owned()),
            ..base.clone()
        };
        assert_eq!(future.expired(), Some(false));
        let garbage = ConnectionInfo {
            expire_time: Some("not-a-time".to_owned()),
            ..base
        };
        assert_eq!(
            garbage.expired(),
            None,
            "an unparseable stamp is unknown, not expired"
        );
    }

    #[test]
    fn jupyter_requests_carry_the_proxy_token_header() {
        let connection = ConnectionInfo {
            url: "https://proxy.example".to_owned(),
            proxy_token: "proxy-token-value".to_owned(),
            expire_time: None,
        };
        let headers = connection.jupyter_headers();
        assert!(headers
            .iter()
            .any(|(name, _)| *name == "X-Colab-Runtime-Proxy-Token"));
    }

    // --- the serving refusal -------------------------------------------------

    #[tokio::test]
    async fn serving_is_refused_with_a_named_reason() {
        let err = serving_refusal().await.expect_err("serving must refuse");
        assert!(matches!(err, ColabError::ServingRefused));
        assert_eq!(err.code(), "serving_unavailable");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(err.details()[0]["reason"], SERVING_REFUSAL_REASON);
    }

    #[tokio::test]
    async fn the_serving_facts_carry_the_same_reason_without_a_request() {
        let facts = serving_facts().await.0;
        assert_eq!(facts["serving"]["supported"], false);
        assert_eq!(facts["serving"]["reason"], SERVING_REFUSAL_REASON);
        assert!(!facts["serving"]["would_change_when"]
            .as_str()
            .expect("a sentence")
            .is_empty());
    }

    // --- lane status ----------------------------------------------------------

    #[tokio::test]
    async fn the_lane_reports_needs_oauth_without_a_credential() {
        let body = status(State(ColabState::new())).await.0;
        assert_eq!(body["lane"], "colab");
        assert_eq!(body["oauth"]["state"], "needs_oauth");
        assert_eq!(body["oauth"]["credential_id"], COLAB_CREDENTIAL_ID);
        assert_eq!(body["billing"]["model"], "colab_compute_units");
        assert_eq!(body["billing"]["compute_units_remaining"], "unknown");
        assert_eq!(body["capabilities"]["serving"], false);
        assert_eq!(body["capabilities"]["runtime_create"], true);
        assert_eq!(body["workloads"], json!(["finetune", "custom"]));
    }

    #[tokio::test]
    async fn the_lane_reports_a_ready_credential_without_printing_it() {
        let state = ColabState::new().with_resolver(Arc::new(FixedResolver {
            scopes: vec![COLAB_SCOPE_FULL.to_owned()],
        }));
        let body = status(State(state)).await.0;
        assert_eq!(body["oauth"]["state"], "ready");
        assert_eq!(body["oauth"]["scopes"][0], COLAB_SCOPE_FULL);
        let text = body.to_string();
        assert!(
            !text.contains("test-access-token"),
            "the token reached the status document: {text}"
        );
    }

    // --- the vault resolver ---------------------------------------------------

    /// A vault in one temporary directory; the grant document is the only entry.
    async fn vault_with(document: Value) -> Arc<tokio::sync::Mutex<mr_core::secret::Vault>> {
        let dir = tempfile::tempdir().expect("tempdir");
        // Leak the directory on purpose: the vault reads lazily through the same path, and the
        // test process is short-lived. (gpu_api keeps its state alive by value; here the resolver
        // only holds the vault handle.)
        let dir = dir.keep();
        let vault = mr_core::secret::Vault::open(&dir).expect("open a fresh vault");
        let vault = Arc::new(tokio::sync::Mutex::new(vault));
        vault
            .lock()
            .await
            .put(COLAB_CREDENTIAL_ID, &document.to_string())
            .expect("store the grant");
        vault
    }

    #[tokio::test]
    async fn a_readonly_grant_is_refused_for_writes_and_allowed_for_reads() {
        let vault = vault_with(json!({
            "access_token": "test-access-token",
            "scopes": [COLAB_SCOPE_READONLY],
        }))
        .await;
        let resolver = VaultCredentialResolver::new(vault);
        match resolver.resolve(true).await {
            Err(ColabError::ScopeInsufficient { required, present }) => {
                assert_eq!(required, COLAB_SCOPE_FULL);
                assert_eq!(present, vec![COLAB_SCOPE_READONLY.to_owned()]);
            }
            other => panic!("expected a scope refusal, got {other:?}"),
        }
        assert!(
            resolver.resolve(false).await.is_ok(),
            "reads stay within the readonly scope"
        );
    }

    #[tokio::test]
    async fn a_missing_credential_reports_needs_oauth_not_a_crash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = Arc::new(tokio::sync::Mutex::new(
            mr_core::secret::Vault::open(dir.path()).expect("open an empty vault"),
        ));
        let resolver = VaultCredentialResolver::new(vault);
        let err = resolver
            .resolve(false)
            .await
            .expect_err("no credential is stored");
        assert!(matches!(err, ColabError::NoCredential(_)));
        assert_eq!(err.code(), "colab_oauth_unavailable");
        assert_eq!(err.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn an_expired_token_without_a_refresher_is_a_hard_stop() {
        let vault = vault_with(json!({
            "access_token": "test-access-token",
            "expires_at": 1,
        }))
        .await;
        let resolver = VaultCredentialResolver::new(vault);
        let err = resolver
            .resolve(false)
            .await
            .expect_err("the token expired");
        assert!(
            matches!(err, ColabError::CredentialRead(_)),
            "expected the expiry report, got {err}"
        );
        assert!(
            err.to_string().contains("expired"),
            "the message should say why: {err}"
        );
    }

    #[tokio::test]
    async fn an_expired_token_with_a_refresher_is_usable() {
        let vault = vault_with(json!({
            "access_token": "test-access-token",
            "refresh_token": "test-refresh-token",
            "expires_at": 1,
        }))
        .await;
        let resolver = VaultCredentialResolver::new(vault);
        let grant = resolver.resolve(false).await.expect("a refresher exists");
        assert!(grant.can_refresh);
    }

    #[tokio::test]
    async fn a_scopeless_grant_is_accepted_and_scoped_decisions_defer_to_the_wire() {
        // An empty `scopes` list means the document does not assert its scopes; the module does
        // not invent a refusal from an absent claim.
        let vault = vault_with(json!({ "access_token": "test-access-token" })).await;
        let resolver = VaultCredentialResolver::new(vault);
        assert!(resolver.resolve(true).await.is_ok());
    }

    // --- grant validation ------------------------------------------------------

    #[test]
    fn a_grant_without_an_access_token_is_refused_with_the_field_named() {
        let err =
            validate_grant_document(&ColabGrantDocument::default()).expect_err("no access token");
        assert!(matches!(err, ColabError::Bad(_)));
        assert!(err.to_string().contains("access_token"), "{err}");
        // An empty token is the same refusal, never a stored empty string.
        let empty = ColabGrantDocument {
            access_token: Some("   ".to_owned()),
            ..ColabGrantDocument::default()
        };
        let err = validate_grant_document(&empty).expect_err("a blank access token");
        assert!(err.to_string().contains("access_token"), "{err}");
    }

    #[test]
    fn a_grant_with_a_newline_in_its_token_is_refused_before_it_can_corrupt_a_header() {
        let document = ColabGrantDocument {
            access_token: Some("fake-access-token\n".to_owned()),
            ..ColabGrantDocument::default()
        };
        let err = validate_grant_document(&document).expect_err("a token with a newline");
        assert!(err.to_string().contains("whitespace"), "{err}");
    }

    #[test]
    fn a_complete_fake_grant_passes_validation() {
        let document = ColabGrantDocument {
            client_id: Some("fake-client-id".to_owned()),
            client_secret: Some("fake-client-secret".to_owned()),
            refresh_token: Some("fake-refresh-token".to_owned()),
            access_token: Some("fake-access-token".to_owned()),
            expires_at: Some(4_102_444_800_000),
            scopes: vec![COLAB_SCOPE_FULL.to_owned()],
            quota_project: Some("fake-project".to_owned()),
        };
        assert!(validate_grant_document(&document).is_ok());
        assert!(grant_document_field_problems(&document).is_none());
    }

    #[test]
    fn grant_field_problems_name_the_field_and_never_the_value() {
        let blank = ColabGrantDocument {
            refresh_token: Some("   ".to_owned()),
            ..ColabGrantDocument::default()
        };
        let problem = grant_document_field_problems(&blank).expect("a blank field is a problem");
        assert!(problem.contains("refresh_token"), "{problem}");
        assert!(
            !problem.contains("   "),
            "the value leaked into the refusal: {problem}"
        );

        // A present-but-blank scope is named, so the operator can fix the list.
        let blank_scope = ColabGrantDocument {
            access_token: Some("fake-access-token".to_owned()),
            scopes: vec![COLAB_SCOPE_FULL.to_owned(), "  ".to_owned()],
            ..ColabGrantDocument::default()
        };
        let problem =
            grant_document_field_problems(&blank_scope).expect("a blank scope is a problem");
        assert!(problem.contains("scopes"), "{problem}");
    }

    #[test]
    fn an_expires_at_that_is_not_an_integer_millisecond_count_is_refused_by_field_name() {
        assert!(grant_field_problem("expires_at", &json!("2030-01-01")).is_some());
        assert!(grant_field_problem("expires_at", &json!(1.5)).is_some());
        assert!(grant_field_problem("expires_at", &json!(4_102_444_800_000i64)).is_none());
        // A string field that arrives as a number is refused by name, and the other way round.
        assert!(grant_field_problem("access_token", &json!(12_345)).is_some());
        assert!(grant_field_problem("access_token", &json!("fake-access-token")).is_none());
    }

    // --- session request validation -------------------------------------------

    fn session(workload: WorkloadKind) -> CreateSessionRequest {
        CreateSessionRequest {
            workload,
            runtime: "runtimes/abc123".to_owned(),
            script: None,
            script_base64: None,
            output_paths: Vec::new(),
            finetune_id: None,
            label: None,
        }
    }

    #[test]
    fn a_custom_job_without_a_script_is_refused() {
        let err = validate_session_request(&session(WorkloadKind::Custom)).expect_err("no script");
        assert!(matches!(err, ColabError::Bad(_)), "got {err}");
    }

    #[test]
    fn a_finetune_job_needs_its_recipe_id_and_no_script() {
        let mut request = session(WorkloadKind::Finetune);
        let err = validate_session_request(&request).expect_err("no finetune_id");
        assert!(matches!(err, ColabError::Bad(_)));
        request.finetune_id = Some("ft-recipe-1".to_owned());
        let (script, _) = validate_session_request(&request).expect("a finetune with an id");
        assert_eq!(script, "# finetune:ft-recipe-1\n");
    }

    #[test]
    fn a_base64_script_is_decoded_and_an_invalid_one_is_refused() {
        use base64::Engine as _;
        let mut request = session(WorkloadKind::Custom);
        request.script_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode("print('hello')\n"));
        let (script, _) = validate_session_request(&request).expect("valid base64");
        assert_eq!(script, "print('hello')\n");
        let mut broken = session(WorkloadKind::Custom);
        broken.script_base64 = Some("not base64 ***".to_owned());
        let err = validate_session_request(&broken).expect_err("invalid base64");
        assert!(matches!(err, ColabError::Bad(_)));
    }

    #[test]
    fn output_paths_must_stay_inside_the_runtime_home() {
        let mut absolute = session(WorkloadKind::Custom);
        absolute.script = Some("print(1)".to_owned());
        absolute.output_paths = vec!["/etc/passwd".to_owned()];
        assert!(
            validate_session_request(&absolute).is_err(),
            "absolute paths leave the runtime"
        );

        let mut traversal = session(WorkloadKind::Custom);
        traversal.script = Some("print(1)".to_owned());
        traversal.output_paths = vec!["../../escape".to_owned()];
        assert!(
            validate_session_request(&traversal).is_err(),
            "parent traversal leaves the runtime"
        );

        let mut inside = session(WorkloadKind::Custom);
        inside.script = Some("print(1)".to_owned());
        inside.output_paths = vec!["outputs/model.safetensors".to_owned()];
        let (_, paths) = validate_session_request(&inside).expect("a relative path");
        assert_eq!(paths, vec!["outputs/model.safetensors".to_owned()]);
    }

    // --- the job record --------------------------------------------------------

    #[test]
    fn the_job_lifecycle_is_queued_upload_execute_fetch_done() {
        let mut job = JobRecord::new(
            "job-1".to_owned(),
            WorkloadKind::Finetune,
            "runtimes/abc123".to_owned(),
            vec!["outputs/adapter.safetensors".to_owned()],
        );
        assert_eq!(job.state, "queued");
        assert_eq!(job.events.len(), 1);
        assert!(!is_terminal(&job.state));

        job.transition("uploading", Some("manarouter_job-1.py".to_owned()));
        job.transition("executing", None);
        job.kernel_id = Some("kernel-1".to_owned());
        job.transition("fetching", None);
        job.outputs = Some(json!({ "outputs/adapter.safetensors": { "size": 12 } }));
        job.transition("completed", None);
        assert!(is_terminal(&job.state));
        assert_eq!(job.events.len(), 5);
        assert!(job.updated_at >= job.created_at);
        // The serialized record names the steps in order and carries no script body.
        let wire = serde_json::to_value(&job).expect("serialize the record");
        let states: Vec<&str> = wire["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["state"].as_str().expect("a state"))
            .collect();
        assert_eq!(
            states,
            ["queued", "uploading", "executing", "fetching", "completed"]
        );
    }

    #[test]
    fn a_failed_job_records_why_and_is_terminal() {
        let mut job = JobRecord::new(
            "job-2".to_owned(),
            WorkloadKind::Custom,
            "runtimes/abc123".to_owned(),
            Vec::new(),
        );
        job.transition("uploading", None);
        job.transition("failed", Some("the kernel never went idle".to_owned()));
        assert!(is_terminal(&job.state));
        assert_eq!(job.error.as_deref(), Some("the kernel never went idle"));
        let last = job.events.last().expect("the failure event");
        assert_eq!(last.state, "failed");
        assert_eq!(last.detail.as_deref(), Some("the kernel never went idle"));
    }

    // --- the path split --------------------------------------------------------

    #[test]
    fn runtime_paths_use_v1beta_and_operations_use_v1() {
        assert_eq!(
            runtime_path("abc123"),
            "https://colaboratory.googleapis.com/v1beta/runtimes/abc123"
        );
        assert_eq!(
            operation_path("operations/xyz"),
            "https://colaboratory.googleapis.com/v1/operations/operations/xyz"
        );
    }

    // --- scopes, quota project, and the stored grant -----------------------------

    #[test]
    fn the_full_scope_satisfies_a_read_but_the_read_only_scope_never_satisfies_a_write() {
        let both = vec![COLAB_SCOPE_FULL.to_owned()];
        assert!(scope_satisfies(&both, COLAB_SCOPE_READONLY, false));
        assert!(scope_satisfies(&both, COLAB_SCOPE_FULL, true));

        let read_only = vec![COLAB_SCOPE_READONLY.to_owned()];
        assert!(scope_satisfies(&read_only, COLAB_SCOPE_READONLY, false));
        assert!(!scope_satisfies(&read_only, COLAB_SCOPE_FULL, true));
    }

    #[test]
    fn a_grant_without_a_quota_project_falls_back_to_googles_published_one() {
        let document: ColabGrantDocument =
            serde_json::from_str(r#"{"access_token":"ya29.x"}"#).expect("the document parses");
        assert_eq!(document.quota_project(), COLAB_QUOTA_PROJECT);
        assert_eq!(COLAB_QUOTA_PROJECT, "1014160490159");
    }

    #[test]
    fn a_grant_names_its_own_quota_project_when_it_has_one() {
        let document: ColabGrantDocument =
            serde_json::from_str(r#"{"access_token":"ya29.x","quota_project":"my-project"}"#)
                .expect("the document parses");
        assert_eq!(document.quota_project(), "my-project");
    }

    #[test]
    fn a_blank_quota_project_is_treated_as_absent() {
        // A field the operator cleared must not be sent: an empty header value is a different
        // request from an absent one, and Google answers it with a different error.
        let document: ColabGrantDocument =
            serde_json::from_str(r#"{"access_token":"ya29.x","quota_project":"   "}"#)
                .expect("the document parses");
        assert_eq!(document.quota_project(), COLAB_QUOTA_PROJECT);
    }

    #[test]
    fn the_scope_constants_are_the_consumer_ones() {
        assert_eq!(
            COLAB_SCOPE_FULL,
            "https://www.googleapis.com/auth/colaboratory"
        );
        assert_eq!(
            COLAB_SCOPE_READONLY,
            "https://www.googleapis.com/auth/colaboratory.readonly"
        );
        assert_eq!(COLAB_API_ROOT, "https://colaboratory.googleapis.com");
        assert_eq!(MAX_CHUNK_BYTES, 50 * 1024 * 1024);
    }
}
