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
//! | `/api/gpu/lanes/colab/login` | POST | start a browser sign-in: returns the consent URL and a session id |
//! | `/api/gpu/lanes/colab/login?session_id=…` | DELETE | abandon the named sign-in |
//! | `/api/gpu/lanes/colab/login/redirect` | POST | deliver a pasted callback to the named sign-in |
//! | `/api/gpu/lanes/colab/login/status` | GET | poll a sign-in by `?session_id=` without blocking: `pending` / `done` (same payload as complete) / `error` / `unknown` |
//! | `/api/gpu/lanes/colab/login/complete` | POST | finish it, store the grant at `colab:oauth`, report the lane state |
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
//! ## Renewing the grant
//!
//! A Google access token lasts an hour. The lane therefore refreshes **before** the request:
//! [`VaultCredentialResolver::resolve`] renews an expired grant and writes the result back over the
//! stored document, so the operator never sees an authentication error for a credential that is
//! perfectly renewable. The recorded expiry can still be wrong — a hand-pasted grant carries none,
//! and a token can be revoked before its hour is up — so every upstream call also goes through
//! [`google_call`], which forces one refresh on a 401 and replays the same request.
//!
//! When the grant cannot be renewed at all, the answer is the sign-in and not Google's error. A
//! revoked refresh token, a missing one, and a second 401 all produce [`relogin_required`], whose
//! message names the panel button (`Sign in with Google`) and the two routes behind it. That is the
//! whole point of the path: `Request had invalid authentication credentials` describes a symptom
//! the operator cannot act on, and the cure is one click they were never told about.
//!
//! ## How to wire it (the injection pattern)
//!
//! `ColabState` is a separate state object, exactly like `lane_kaggle::KaggleState`. This module
//! defines [`CredentialResolver`], the trait its credential source must satisfy, and
//! [`ColabState::with_vault_resolver`], the vault-backed implementation for the documented grant
//! document. Production wires it in `api::guarded_router` with the vault and the OAuth session
//! store, which is what makes the browser login routes work:
//!
//! ```ignore
//! .merge(crate::colab_api::routes(
//!     ColabState::with_vault_resolver(state.vault.clone())
//!         .with_login(Arc::new(state.oauth_sessions.clone()), state.vault.clone()),
//! ))
//! ```

mod cloud;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Query, State};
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

/// The project Google names when the caller may not use the quota project the lane sent.
///
/// A user credential calling `colaboratory.googleapis.com` must name a Cloud project it may
/// bill, and Google answers this exact sentence when it may not use the one it was sent. The
/// lane matches on it so the failure is reported as the setup step it is instead of as an
/// upstream error the operator cannot act on.
const USER_PROJECT_DENIED_MARKER: &str = "does not have required permission to use project";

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
    /// Google refused the quota project the call named. 403: a Cloud-side setup step, not a
    /// problem with the grant — the operator has to name a project they own, or enable the API
    /// there.
    QuotaProjectDenied { project: String },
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
            Self::QuotaProjectDenied { project } => write!(
                f,
                "Google refused quota project `{project}`. Enable the Colab API in a Cloud project your Google account can use, then choose Quota project beside the Colab account in GPU rentals and save the project ID."
            ),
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
            Self::QuotaProjectDenied { .. } => "colab_quota_project_denied",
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
            Self::ScopeInsufficient { .. } | Self::QuotaProjectDenied { .. } => {
                StatusCode::FORBIDDEN
            }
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
            Self::QuotaProjectDenied { project } => vec![json!({ "quota_project": project })],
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
    pub automatic_project: Option<String>,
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

    /// Repair the grant after Google refused `rejected` with a 401, and return the replacement.
    ///
    /// The pre-flight refresh in [`resolve`](Self::resolve) decides from the grant's *recorded*
    /// expiry, and a record can be wrong — a hand-pasted grant with a stale `expires_at`, or a
    /// token revoked before its hour is up. Only the caller that saw the refusal knows the token
    /// is dead, so the repair is a separate step rather than a guess made in `resolve`.
    ///
    /// The default is the honest answer for a resolver whose credential cannot be renewed: there
    /// is no repair, and the refusal has to reach the operator as the action it requires.
    async fn refresh_after_rejection(
        &self,
        rejected: &str,
        _write: bool,
    ) -> Result<OAuthGrant, ColabError> {
        Err(ColabError::CredentialRead(format!(
            "Google refused the Colab access token and this deployment's credential source cannot \
             renew it; re-run the Colab login: {COLAB_RELOGIN_HINT} (rejected token ending \
             `{}`)",
            tail_of(rejected)
        )))
    }
}

/// The last few characters of a token, for an error that has to tell two grants apart without
/// ever printing one.
fn tail_of(token: &str) -> &str {
    let start = token.len().saturating_sub(4);
    &token[start..]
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
/// Written by whichever path minted the grant: the panel's browser sign-in
/// (`POST /api/gpu/lanes/colab/login` then `/login/complete`), which is the only path that
/// produces a renewable grant, or an operator pasting one through the rental-account form
/// (`POST /api/gpu/apply` action `create-account`, platform `colab`). Both validate it with
/// [`validate_grant_document`] and store it at [`COLAB_CREDENTIAL_ID`].
///
/// The one thing this module does rewrite is the token half: [`refresh_grant`] puts the renewed
/// access token (and expiry) back over the stored document, so the next request starts from a
/// live token instead of replaying the refresh. It never adds or drops the client identity, the
/// scopes or the quota project — those describe how the grant was minted and are the operator's.
///
/// Never logged, never echoed: a `Debug` or `Serialize` of a grant is a credential on the wire,
/// so nothing in this file produces one.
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
    /// Identifies the project automatic setup may use for this signed-in account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_project: Option<String>,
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
///
/// The refusal names the sign-in, not just the field: this is the message an operator sees when
/// they try to record a Colab account with nothing filled in, and the answer they need is the
/// button that mints a renewable grant rather than a hint to hand-craft a token that expires
/// within the hour.
pub fn validate_grant_document(document: &ColabGrantDocument) -> Result<(), ColabError> {
    let Some(token) = document.access_token.as_deref() else {
        return Err(ColabError::Bad(
            "the grant document needs an `access_token`: the OAuth access token the lane sends as a bearer credential. Press \"Sign in with Google\" in the Add account window (POST /api/gpu/lanes/colab/login, then /login/complete) to mint one, or paste a token you already hold"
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
    /// The transport a refresh goes through. `None` means the process-wide HTTP client, which
    /// is what production uses; tests inject a scripted one.
    transport: Option<Arc<dyn mr_core::oauth::flow::OAuthHttp>>,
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
            transport: None,
        }
    }

    /// Answer token calls through `transport` instead of the process-wide HTTP client.
    pub fn with_transport(mut self, transport: Arc<dyn mr_core::oauth::flow::OAuthHttp>) -> Self {
        self.transport = Some(transport);
        self
    }
}

/// How long before its recorded expiry an access token is refreshed.
///
/// Google issues hour-long tokens, and the same five-minute lead every other platform here uses
/// means a request that starts seconds before expiry does not go out with a bearer that dies in
/// flight.
const ACCESS_TOKEN_LEAD: std::time::Duration = std::time::Duration::from_secs(300);

/// The sentence every failure to renew a Colab grant ends with.
///
/// This is the operator's whole recovery procedure, so it is one constant: a permanent refresh
/// failure, an expired grant with no refresh token, and the 401 that says the token died anyway
/// all tell the human to do the same thing, and the panel and the API answer must not drift
/// apart in how they say it.
const COLAB_RELOGIN_HINT: &str = "open the panel's GPU rentals tab, choose Add account, pick Google Colab and press \"Sign in with Google\" (or POST /api/gpu/lanes/colab/login and then /login/complete); a pasted access token expires within the hour and cannot renew itself";

/// Read the stored grant document, mapping every storage failure onto the lane's errors.
async fn read_grant_document(
    vault: &Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: &str,
) -> Result<ColabGrantDocument, ColabError> {
    let vault = vault.lock().await;
    stored_grant(&vault, credential_id)
}

fn stored_grant(
    vault: &mr_core::secret::Vault,
    credential_id: &str,
) -> Result<ColabGrantDocument, ColabError> {
    let stored = vault
        .get(credential_id)
        .map_err(|error| {
            ColabError::CredentialRead(format!("the vault could not be read: {error}"))
        })?
        .ok_or_else(|| {
            ColabError::NoCredential(format!(
                "the vault holds no Colab credential at `{credential_id}`"
            ))
        })?;
    serde_json::from_str(&stored).map_err(|e| {
        ColabError::CredentialRead(format!(
            "the Colab credential is not a valid grant document: {e}"
        ))
    })
}

/// Write a refreshed grant back over the stored document, so the next reader starts from the new
/// access token instead of replaying the refresh on every request.
async fn write_grant_document(
    vault: &Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: &str,
    document: &ColabGrantDocument,
) -> Result<(), ColabError> {
    let text = serde_json::to_string(document).map_err(|e| {
        ColabError::CredentialRead(format!("the refreshed grant could not be serialised: {e}"))
    })?;
    let mut handle = vault.lock().await;
    handle.put_and_flush(credential_id, &text).map_err(|e| {
        ColabError::CredentialRead(format!(
            "the refreshed Colab grant could not be stored: {e}"
        ))
    })
}

/// A grant that cannot be renewed, said in the terms the operator can act on.
///
/// `detail` names what failed; the hint names the button. A bare Google 401 is exactly the answer
/// that made this lane unusable, because it describes the symptom and not the cure.
fn relogin_required(detail: impl std::fmt::Display) -> ColabError {
    ColabError::CredentialRead(format!(
        "{detail}; re-run the Colab login: {COLAB_RELOGIN_HINT}"
    ))
}

/// The client identity a stored grant must be refreshed with.
///
/// The grant names one only when it was minted in an operator's own Cloud project; the login this
/// router performs uses Google's published colab-cli client, and a refresh has to present the same
/// client that minted the refresh token or Google answers `invalid_client`.
fn grant_client(document: &ColabGrantDocument) -> Result<mr_core::oauth::ColabClient, ColabError> {
    match (&document.client_id, &document.client_secret) {
        (Some(id), Some(secret)) if !id.trim().is_empty() && !secret.trim().is_empty() => {
            mr_core::oauth::ColabClient::new(id, secret).map_err(|e| {
                ColabError::CredentialRead(format!(
                    "the grant's own OAuth client cannot be used: {e}"
                ))
            })
        }
        (Some(_), None) | (None, Some(_)) => Err(ColabError::CredentialRead(
            "the grant names half of an OAuth client: a client id and a client secret are only \
             useful together, and the refresh cannot borrow the missing half from Google's \
             published colab-cli client"
                .to_owned(),
        )),
        _ => Ok(mr_core::oauth::ColabClient::published()),
    }
}

/// Whether the access token is spent, or close enough that sending it wastes the round trip.
fn access_token_expired(document: &ColabGrantDocument, now_ms: i64) -> bool {
    match document.expires_at {
        // A stored expiry is Google's own answer, converted once when the grant was parsed.
        Some(expires_at) => {
            expires_at.saturating_sub(ACCESS_TOKEN_LEAD.as_millis() as i64) <= now_ms
        }
        // An absent expiry is unknown, not spent. Treating it as expired would refuse every
        // hand-pasted grant — those carry no expiry — even though such a grant is exactly the
        // one that keeps working until Google says otherwise. The 401 repair is what covers
        // this case, so the token is sent and the refusal is handled on the answer.
        None => false,
    }
}

/// Refresh an expired grant and store the result.
async fn refresh_grant(
    vault: &Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: &str,
    document: &mut ColabGrantDocument,
    transport: Option<&Arc<dyn mr_core::oauth::flow::OAuthHttp>>,
) -> Result<(), ColabError> {
    let Some(refresh_token) = document
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
    else {
        return Err(relogin_required(
            "the stored Colab grant cannot be renewed: it carries no refresh_token and its \
             access token is expired or missing",
        ));
    };
    let client = grant_client(document)?;
    // The transport is injectable so the refresh can be exercised against a scripted answer:
    // the failure mode this path fixes is a Google answer, and a test that cannot produce one
    // would have to reach the network to prove anything.
    let shared;
    let http: &dyn mr_core::oauth::flow::OAuthHttp = match transport {
        Some(transport) => transport.as_ref(),
        None => {
            shared = mr_core::oauth::flow::Http::shared().map_err(|e| {
                ColabError::CredentialRead(format!(
                    "the Colab refresh transport could not be built: {e}"
                ))
            })?;
            shared
        }
    };
    let tokens = mr_core::oauth::Colab::new()
        .refresh_with(http, &client, &refresh_token)
        .await
        .map_err(|error| {
            // A permanent failure means Google will never accept this refresh token again, so the
            // only cure is a new sign-in. A transient one is worth the operator's next click, so
            // it is reported as what it is rather than dressed up as a credential problem.
            if mr_core::oauth::refresh::is_permanent(&error) {
                relogin_required(format!("the Colab refresh was rejected: {error}"))
            } else {
                ColabError::CredentialRead(format!("the Colab refresh failed: {error}"))
            }
        })?;
    // Google only returns a new refresh token on a consent grant, so the old one is kept when the
    // answer omits it — dropping it would leave a grant that can be refreshed exactly once.
    document.access_token = Some(tokens.access_token);
    if let Some(rotated) = tokens.refresh_token {
        document.refresh_token = Some(rotated);
    }
    document.expires_at = Some(tokens.expires_at.as_millis());
    if !tokens.scopes.is_empty() {
        document.scopes = tokens.scopes;
    }
    write_grant_document(vault, credential_id, document).await
}

impl VaultCredentialResolver {
    /// The scope pre-flight and the wire shape, once the document holds a live token.
    fn grant_from(
        &self,
        document: ColabGrantDocument,
        write: bool,
    ) -> Result<OAuthGrant, ColabError> {
        let access_token = document.access_token.clone().unwrap_or_default();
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
        let can_refresh = document
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty());
        Ok(OAuthGrant {
            access_token,
            scopes: document.scopes,
            can_refresh,
            quota_project,
            automatic_project: document.automatic_project,
        })
    }

    /// Repair a grant after Google refused the access token with a 401.
    ///
    /// The pre-flight refresh decides from the *recorded* expiry, and the record can be wrong: an
    /// operator pastes a grant with a stale or missing `expires_at`, or the token is revoked
    /// before its hour is up. This is the second half of the fix — a 401 forces the refresh the
    /// pre-flight skipped, and a grant that still cannot be renewed reports the re-login the
    /// operator has to perform instead of forwarding Google's bare authentication error.
    pub(crate) async fn repair_after_unauthorized(
        &self,
        rejected: &str,
        write: bool,
    ) -> Result<OAuthGrant, ColabError> {
        let mut document = read_grant_document(&self.vault, &self.credential_id).await?;
        // Nothing new to refresh with: the caller was refused with the very token this grant
        // holds and the grant says it cannot renew itself.
        if document.access_token.as_deref() == Some(rejected) && document.refresh_token.is_none() {
            return Err(relogin_required(
                "Google refused the stored Colab access token and the grant carries no refresh_token",
            ));
        }
        refresh_grant(
            &self.vault,
            &self.credential_id,
            &mut document,
            self.transport.as_ref(),
        )
        .await?;
        if document.access_token.is_none() {
            return Err(relogin_required(
                "the refreshed grant carries no access_token",
            ));
        }
        self.grant_from(document, write)
    }
}

#[async_trait::async_trait]
impl CredentialResolver for VaultCredentialResolver {
    async fn resolve(&self, write: bool) -> Result<OAuthGrant, ColabError> {
        let mut document = read_grant_document(&self.vault, &self.credential_id).await?;
        let now_ms = mr_core::ids::now_millis();
        // Refresh *before* the request, not after the 401: an expired token that is renewed here
        // never reaches Google, and the operator never sees an authentication error for a grant
        // that is perfectly renewable. A document with no access token at all is refreshed for
        // the same reason — `refresh_grant` is the only thing that can put one there, and it
        // reports the re-login when the grant carries no refresh token either.
        if document.access_token.is_none() || access_token_expired(&document, now_ms) {
            refresh_grant(
                &self.vault,
                &self.credential_id,
                &mut document,
                self.transport.as_ref(),
            )
            .await?;
        }
        self.grant_from(document, write)
    }

    async fn refresh_after_rejection(
        &self,
        rejected: &str,
        write: bool,
    ) -> Result<OAuthGrant, ColabError> {
        self.repair_after_unauthorized(rejected, write).await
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
    /// supersedes the previous attempt.
    pending_login: Arc<tokio::sync::Mutex<Option<String>>>,
    /// An operator-supplied quota project per sign-in, keyed by session id. `POST .../login`
    /// records it here when the body names one; `login_complete` and the status route read it
    /// back when the body of the completion does not repeat it, so the stored grant carries the
    /// operator's project without asking twice. Entries are pruned when a newer sign-in starts.
    quota_projects: Arc<tokio::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// The OAuth platform the browser sign-in runs through. `None` resolves to the registered
    /// `colab` platform; tests inject a stub here so the whole flow — authorization URL, code
    /// exchange, identity — runs offline.
    login_platform: Option<&'static dyn mr_core::oauth::OAuthPlatform>,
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
            quota_projects: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            login_platform: None,
        }
    }

    /// Inject the credential source. This is the wiring step the module cannot guess.
    pub fn with_resolver(mut self, resolver: Arc<dyn CredentialResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Convenience constructor for the vault-backed resolver over the documented grant document.
    pub fn with_vault_resolver(vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>) -> Self {
        Self::new()
            .with_resolver(Arc::new(VaultCredentialResolver::new(vault)))
            .with_executor(Arc::new(JupyterRuntimeExecutor))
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

    /// The platform this state's browser sign-in runs through.
    fn login_platform(&self) -> &'static dyn mr_core::oauth::OAuthPlatform {
        self.login_platform.unwrap_or_else(|| {
            mr_core::oauth::platform("colab").expect("the colab platform is registered")
        })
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
    /// Stable identifier for the listed spec.
    pub key: String,
    /// `VARIANT_GPU` / `VARIANT_CPU` / `VARIANT_TPU`.
    pub variant: String,
    /// The accelerator id (`T4`, `L4`, `A100`, `NONE`, ...), discovered rather than hardcoded.
    pub accelerator: String,
    /// `SHAPE_STANDARD` / `SHAPE_HIGHMEM`.
    pub shape: String,
    /// Eligibility reported by Google. Older replies may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible: Option<bool>,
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

/// Parse Google's runtime key, retaining a name when an older response supplies one.
pub fn parse_runtime_spec(resource: &Value) -> Option<RuntimeSpec> {
    let spec = resource.get("spec").unwrap_or(resource);
    let key = spec.get("key")?;
    let variant = key.get("variant")?.as_str()?.to_owned();
    let accelerator = key.get("accelerator")?.as_str()?.to_owned();
    let shape = key.get("shape")?.as_str()?.to_owned();
    let key = [resource.get("name"), key.get("name")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{variant}/{accelerator}/{shape}"));
    let eligible = resource
        .get("eligible")
        .or_else(|| spec.get("eligible"))
        .and_then(Value::as_bool);
    Some(RuntimeSpec {
        key,
        variant,
        accelerator,
        shape,
        eligible,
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

#[cfg(test)]
mod runtime_spec_tests {
    use super::*;

    #[test]
    fn caller_supplied_ids_cannot_leave_their_path_segment() {
        assert_eq!(
            runtime_path("../../x?y"),
            format!("{COLAB_API_ROOT}/v1beta/runtimes/..%2F..%2Fx%3Fy")
        );
        assert_eq!(
            runtime_path(".."),
            format!("{COLAB_API_ROOT}/v1beta/runtimes/%2E%2E")
        );
        assert_eq!(
            operation_path("operations/abc"),
            format!("{COLAB_API_ROOT}/v1/operations/operations/abc")
        );
    }

    #[test]
    fn discovery_handles_current_unnamed_specs_and_preserves_eligibility() {
        let specs = parse_runtime_specs(&json!({"runtimeSpecs": [
            {
                "key": {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"},
                "eligible": true
            },
            {
                "key": {"variant": "VARIANT_GPU", "accelerator": "A100", "shape": "SHAPE_HIGHMEM"},
                "eligible": false
            },
            {
                "name": "legacy-l4",
                "spec": {"key": {"variant": "VARIANT_GPU", "accelerator": "L4", "shape": "SHAPE_STANDARD"}}
            },
            {"key": {"variant": "VARIANT_GPU"}}
        ]}));
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].key, "VARIANT_GPU/T4/SHAPE_STANDARD");
        assert_eq!(specs[0].eligible, Some(true));
        assert_eq!(specs[1].eligible, Some(false));
        assert_eq!(specs[2].key, "legacy-l4");
        assert_eq!(specs[2].eligible, None);
    }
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
            eligible: None,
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
    /// Remote script path uploaded to the Jupyter server for execution.
    pub remote_path: Option<String>,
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

/// Real Jupyter Server executor talking directly to the Colab runtime's `connectionInfo`.
///
/// Uses only documented Jupyter Server endpoints (`/api/kernels`, `/api/contents/{path}`,
/// `/api/kernels/{kernel_id}/channels`, `/files/{path}`) authenticated with
/// `X-Colab-Runtime-Proxy-Token`.
pub struct JupyterRuntimeExecutor;

fn jupyter_ws_url(base_url: &str, kernel_id: &str) -> Result<String, ColabError> {
    let trimmed = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(ColabError::Jupyter(format!(
            "unsupported runtime connection URL scheme: {trimmed}"
        )));
    };
    Ok(format!(
        "{ws_base}/api/kernels/{}/channels",
        urlencoding::encode(kernel_id)
    ))
}

async fn jupyter_request(
    ctx: &SessionContext,
    method: http::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(http::StatusCode, bytes::Bytes), ColabError> {
    let url = format!("{}{path}", ctx.connection.url.trim_end_matches('/'));
    let mut builder = http::Request::builder().method(method).uri(&url);
    for (name, value) in ctx.connection.jupyter_headers() {
        builder = builder.header(name, value);
    }
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let payload = body.unwrap_or_default();
    let request = builder
        .body(http_body_util::Full::new(bytes::Bytes::from(payload)))
        .map_err(|e| ColabError::Jupyter(format!("cannot build Jupyter request: {e}")))?;
    let client = sync_client().map_err(ColabError::Internal)?;
    let response = tokio::time::timeout(UPSTREAM_TIMEOUT, client.request(request))
        .await
        .map_err(|_| ColabError::Jupyter("Jupyter runtime timed out".to_owned()))?
        .map_err(|e| ColabError::Jupyter(format!("cannot reach Jupyter runtime: {e}")))?;
    let status = response.status();
    let bytes = tokio::time::timeout(UPSTREAM_TIMEOUT, response.into_body().collect())
        .await
        .map_err(|_| ColabError::Jupyter("Jupyter response body timed out".to_owned()))?
        .map_err(|e| ColabError::Jupyter(format!("cannot read Jupyter response: {e}")))?
        .to_bytes();
    Ok((status, bytes))
}

#[async_trait::async_trait]
impl RuntimeExecutor for JupyterRuntimeExecutor {
    async fn start_kernel(&self, ctx: &SessionContext) -> Result<String, ColabError> {
        let body = serde_json::to_vec(&json!({ "name": "python3" }))
            .map_err(|e| ColabError::Jupyter(format!("cannot encode kernel request: {e}")))?;
        let (status, bytes) =
            jupyter_request(ctx, http::Method::POST, "/api/kernels", Some(body)).await?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            return Err(ColabError::Jupyter(format!(
                "POST /api/kernels returned {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ColabError::Jupyter(format!("invalid /api/kernels JSON: {e}")))?;
        parsed
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ColabError::Jupyter("Jupyter /api/kernels returned no id".to_owned()))
    }

    async fn upload_script(
        &self,
        ctx: &SessionContext,
        remote_path: &str,
        script: &str,
    ) -> Result<(), ColabError> {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
        let payload = json!({
            "type": "file",
            "format": "base64",
            "content": encoded,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|e| ColabError::Jupyter(format!("cannot encode upload payload: {e}")))?;
        let path = format!("/api/contents/{}", urlencoding::encode(remote_path));
        let (status, bytes) = jupyter_request(ctx, http::Method::PUT, &path, Some(body)).await?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            return Err(ColabError::Jupyter(format!(
                "PUT {path} returned {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        Ok(())
    }

    async fn execute(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError> {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        use tokio_tungstenite::tungstenite::Message;

        let remote_path = ctx.remote_path.as_deref().ok_or_else(|| {
            ColabError::Jupyter("missing uploaded script path for execution".to_owned())
        })?;
        let path_literal = serde_json::to_string(remote_path)
            .map_err(|e| ColabError::Jupyter(format!("cannot encode script path: {e}")))?;
        let code = format!("exec(compile(open({path_literal}).read(), {path_literal}, 'exec'))");

        let ws_url = jupyter_ws_url(&ctx.connection.url, kernel_id)?;
        let mut request = ws_url
            .into_client_request()
            .map_err(|e| ColabError::Jupyter(format!("cannot build WebSocket request: {e}")))?;
        for (name, value) in ctx.connection.jupyter_headers() {
            let header_name = http::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| ColabError::Jupyter(format!("invalid header name: {e}")))?;
            let header_value = http::header::HeaderValue::from_str(&value)
                .map_err(|e| ColabError::Jupyter(format!("invalid header value: {e}")))?;
            request.headers_mut().insert(header_name, header_value);
        }

        let (mut ws, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| ColabError::Jupyter(format!("WebSocket connect failed: {e}")))?;

        let msg_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let execute_request = json!({
            "header": {
                "msg_id": msg_id,
                "username": "manarouter",
                "session": session_id,
                "msg_type": "execute_request",
                "version": "5.3",
            },
            "parent_header": {},
            "metadata": {},
            "content": {
                "code": code,
                "silent": false,
                "store_history": false,
                "user_expressions": {},
                "allow_stdin": false,
                "stop_on_error": true,
            },
            "channel": "shell",
        });
        ws.send(Message::Text(execute_request.to_string().into()))
            .await
            .map_err(|e| ColabError::Jupyter(format!("cannot send execute_request: {e}")))?;

        let mut exec_error: Option<String> = None;
        while let Some(frame) = ws.next().await {
            let frame =
                frame.map_err(|e| ColabError::Jupyter(format!("WebSocket read failed: {e}")))?;
            let Message::Text(text) = frame else {
                continue;
            };
            let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let parent_id = msg
                .get("parent_header")
                .and_then(|p| p.get("msg_id"))
                .and_then(Value::as_str);
            if parent_id != Some(msg_id.as_str()) {
                continue;
            }
            let msg_type = msg
                .get("msg_type")
                .or_else(|| msg.get("header").and_then(|h| h.get("msg_type")))
                .and_then(Value::as_str)
                .unwrap_or("");
            match msg_type {
                "error" => {
                    let ename = msg
                        .get("content")
                        .and_then(|c| c.get("ename"))
                        .and_then(Value::as_str)
                        .unwrap_or("Error");
                    let evalue = msg
                        .get("content")
                        .and_then(|c| c.get("evalue"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    exec_error = Some(format!("{ename}: {evalue}"));
                }
                "execute_reply" => {
                    if msg
                        .get("content")
                        .and_then(|c| c.get("status"))
                        .and_then(Value::as_str)
                        == Some("error")
                        && exec_error.is_none()
                    {
                        let evalue = msg
                            .get("content")
                            .and_then(|c| c.get("evalue"))
                            .and_then(Value::as_str)
                            .unwrap_or("execution failed");
                        exec_error = Some(evalue.to_owned());
                    }
                }
                "status"
                    if msg
                        .get("content")
                        .and_then(|c| c.get("execution_state"))
                        .and_then(Value::as_str)
                        == Some("idle") =>
                {
                    let _ = ws.close(None).await;
                    return match exec_error {
                        Some(err) => Err(ColabError::Jupyter(err)),
                        None => Ok(()),
                    };
                }
                _ => {}
            }
        }
        Err(exec_error
            .map(ColabError::Jupyter)
            .unwrap_or_else(|| ColabError::Jupyter("kernel channel closed before idle".to_owned())))
    }

    async fn fetch_file(&self, ctx: &SessionContext, path: &str) -> Result<Vec<u8>, ColabError> {
        let trimmed = path.trim_start_matches('/');
        let encoded_path = trimmed
            .split('/')
            .map(urlencoding::encode)
            .collect::<Vec<_>>()
            .join("/");
        let uri_path = format!("/files/{encoded_path}");
        let (status, bytes) = jupyter_request(ctx, http::Method::GET, &uri_path, None).await?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            return Err(ColabError::Jupyter(format!(
                "GET {uri_path} returned {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        Ok(bytes.to_vec())
    }

    async fn delete_kernel(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError> {
        let path = format!("/api/kernels/{}", urlencoding::encode(kernel_id));
        let (status, bytes) = jupyter_request(ctx, http::Method::DELETE, &path, None).await?;
        if !status.is_success() && status != http::StatusCode::NOT_FOUND {
            let text = String::from_utf8_lossy(&bytes);
            return Err(ColabError::Jupyter(format!(
                "DELETE {path} returned {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        Ok(())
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
    format!("{COLAB_API_ROOT}/v1beta/runtimes/{}", encode_segment(id))
}

/// The operations path — `v1`, not `v1beta`.
///
/// Slashes in `name` are kept (an operation name may carry its `operations/` prefix); every
/// segment is still encoded.
pub fn operation_path(name: &str) -> String {
    let name = name
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("{COLAB_API_ROOT}/v1/operations/{name}")
}

/// One caller-supplied path segment, made inert: `/`, `?`, `#` and spaces are percent-encoded, and
/// a `.`/`..` segment cannot climb out of the resource path the grant's bearer token is sent to.
fn encode_segment(segment: &str) -> String {
    if segment.chars().all(|ch| ch == '.') {
        return segment.replace('.', "%2E");
    }
    urlencoding::encode(segment).into_owned()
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

/// Whether an upstream failure is Google refusing the credential.
///
/// A 401 means the access token was not accepted — expired, revoked, or minted for another
/// client. Nothing else in the lane's error set is repairable by a refresh, so this predicate is
/// what decides whether the grant is renewed and the call replayed or the error is final.
fn is_credential_refusal(error: &ColabError) -> bool {
    matches!(error, ColabError::Upstream(401, _))
}

/// The project named by Google's refusal to let this caller use the quota project it sent.
///
/// Only a 403 whose body carries the documented marker counts: a plain 403 is a scope or
/// permission answer about the *Colab resource*, and dressing that up as a quota-project problem
/// would send the operator to the Cloud console for something that is not there.
fn quota_project_refusal(status: http::StatusCode, body: &str) -> Option<String> {
    if status != http::StatusCode::FORBIDDEN {
        return None;
    }
    let message = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        v.get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    })?;
    if !message.contains(USER_PROJECT_DENIED_MARKER) {
        return None;
    }
    Some(quota_project_from_message(&message).unwrap_or_else(|| COLAB_QUOTA_PROJECT.to_owned()))
}

/// The project id inside Google's refusal sentence, when the sentence names one.
fn quota_project_from_message(message: &str) -> Option<String> {
    let tail = message
        .split(USER_PROJECT_DENIED_MARKER)
        .nth(1)?
        .trim_start();
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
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
        // A refused quota project is a Cloud-side setup step, not a lane failure, and the
        // operator cannot act on Google's sentence alone. It is classified here, while the body
        // that names the project is still in hand.
        if let Some(project) = quota_project_refusal(status, &body) {
            return Err(ColabError::QuotaProjectDenied { project });
        }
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

/// Run one Colab call, renewing the grant if Google refuses the access token.
///
/// This is the whole reason `specs` no longer answers a bare 401: the first attempt may carry a
/// token the grant's recorded expiry called live, and when Google disagrees the lane refreshes
/// once and replays the *same* request. A second refusal — or a grant that cannot be renewed —
/// comes back as `relogin_required`, which names the sign-in the operator has to perform instead
/// of forwarding Google's authentication error as if it were the whole story.
async fn google_call(
    state: &ColabState,
    request: &ColabRequest,
    write: bool,
) -> ColabResult<Value> {
    let first = state.resolver.resolve(write).await?;
    match call_google(request.build(&first)?).await {
        Ok(payload) => Ok(payload),
        Err(error) if is_credential_refusal(&error) => {
            let rejected = first.access_token.clone();
            let repaired = match state
                .resolver
                .refresh_after_rejection(&rejected, write)
                .await
            {
                Ok(grant) => grant,
                // The repair failed, and that failure is more useful than the 401 it was
                // repairing: it says whether the grant could not be renewed at all or whether
                // Google refused the replacement too.
                Err(repair_error) => return Err(repair_error),
            };
            match call_google(request.build(&repaired)?).await {
                Ok(payload) => Ok(payload),
                Err(ColabError::Upstream(401, _)) => Err(relogin_required(
                    "Google refused the refreshed Colab access token as well; the grant has to be \
                     replaced",
                )),
                Err(other) => Err(other),
            }
        }
        Err(other) => Err(other),
    }
}

// ---------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------

/// The lane's router.
///
/// The state is taken explicitly (rather than read from `AppState`) because the credential source
/// is an injected [`CredentialResolver`]: `api::guarded_router` merges this with the vault-backed
/// resolver and the OAuth session store, and a test merges it with a fixed one. See the module
/// docs for the wiring.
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
        .route("/api/gpu/lanes/colab/login/status", get(login_status))
        .route("/api/gpu/lanes/colab/login/complete", post(login_complete))
        .route(
            "/api/gpu/lanes/colab/cloud/projects",
            get(cloud::projects).post(cloud::create_project),
        )
        .route("/api/gpu/lanes/colab/cloud/enable", post(cloud::enable))
        .route(
            "/api/gpu/lanes/colab/cloud/select",
            post(cloud::select_existing),
        )
        .route("/api/gpu/lanes/colab/login/redirect", post(login_redirect))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Handlers — Google surface
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Handlers — browser login
// ---------------------------------------------------------------------------

/// The sentence a sign-in that stored Google's project gets back, and the one the panel shows
/// when a call is then refused with `colab_quota_project_denied`.
///
/// It is a constant because three places have to say the same thing: the completion answer, the
/// status poll's `done` payload, and the lane's documentation. A note that only some of them
/// carried would leave the operator with a sign-in that "worked" and a first call that did not,
/// which is exactly the failure this field exists to prevent.
const QUOTA_PROJECT_NOTE: &str = "Colab API calls need a Google Cloud quota project.";

/// The provider id every Colab login session is bound to.
///
/// The session store keys attempts by provider id; the Colab lane has no provider record, so
/// the lane's own stable name stands in. Binding is still enforced: a completion naming a
/// different id finds no session, exactly as it would for a real provider.
const COLAB_LOGIN_PROVIDER: &str = "colab-lane";

/// Read the optional `quota_project` string out of a login request body.
///
/// Trimmed, and dropped when it trims to nothing — an empty field means "no preference", not
/// "bill against an empty project name", which Google would refuse with its own 400.
fn body_quota_project(body: &Option<Json<Value>>) -> Option<String> {
    body.as_ref()
        .and_then(|Json(value)| value.get("quota_project"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The account-id suggestion for the panel's Add-account form: the email's local part,
/// sanitized to the characters the account-id field accepts (`[a-z0-9-]`).
///
/// Deterministic and reversible by eye: "First.Last@Example.COM" becomes "first-last". An email
/// that sanitizes to nothing (all punctuation) falls back to the resolved identity id, so the
/// suggestion is never an empty string.
fn suggested_account_id(identity: &mr_core::oauth::AccountIdentity) -> String {
    let from_email = identity
        .email
        .as_deref()
        .and_then(|email| email.split('@').next())
        .map(|local| {
            let mut out = String::new();
            let mut last_dash = false;
            for ch in local.chars() {
                if ch.is_ascii_alphanumeric() {
                    out.push(ch.to_ascii_lowercase());
                    last_dash = false;
                } else if !last_dash && !out.is_empty() {
                    out.push('-');
                    last_dash = true;
                }
            }
            out
        })
        .filter(|s| !s.is_empty());
    from_email.unwrap_or_else(|| identity.id.clone())
}

// A stable project ID survives a timeout, another browser, or an eventually consistent search.
fn automatic_colab_project(account_id: &str) -> String {
    let hash = crate::api::sha256_hex(&format!("manarouter-colab-project:{account_id}"));
    format!("manarouter-colab-{}", &hash[..13])
}

/// The `done` payload shared by the blocking completion and the status poll's final answer.
///
/// One function, so the two paths cannot drift: the panel renders either answer with the same
/// code. `quota_project` is `Some` when the operator's project was stored and `None` when
/// Google's published one was — the None case carries [`QUOTA_PROJECT_NOTE`].
fn login_done_payload(
    identity: &mr_core::oauth::AccountIdentity,
    lane: Value,
    quota_project: Option<&str>,
) -> Value {
    let (project, note) = match quota_project {
        Some(project) => (json!(project), Value::Null),
        None => (json!(COLAB_QUOTA_PROJECT), json!(QUOTA_PROJECT_NOTE)),
    };
    let automatic_project = quota_project
        .is_none()
        .then(|| automatic_colab_project(&identity.id));
    json!({
        "state": "done",
        "account": {
            "id": identity.id,
            "label": identity.label,
            "email": identity.email,
        },
        "suggested_account_id": suggested_account_id(identity),
        "suggested_label": identity.label,
        "quota_project": project,
        "automatic_project": automatic_project,
        "quota_project_note": note,
        "lane": lane,
    })
}

/// The `pending` answer of the status poll, with the retry cadence the panel should keep.
fn login_pending_payload(retry_after_seconds: u64) -> Value {
    json!({
        "state": "pending",
        "retry_after_seconds": retry_after_seconds,
    })
}

/// `POST /api/gpu/lanes/colab/login` — start a browser sign-in.
///
/// Binds a loopback listener, returns the Google authorization URL, and keeps the attempt in
/// the session store under a session id. The browser lands back on the listener; the completion
/// call below then exchanges the code and stores the grant. Nothing here is a secret: the URL
/// carries only the public client id and the PKCE challenge.
async fn login_start(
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
    let mut pending = state.pending_login.lock().await;
    let (session_id, authorization_url) = sessions
        .start_browser(state.login_platform(), COLAB_LOGIN_PROVIDER.to_owned())
        .await
        .map_err(|message| ColabErrorResponse(ColabError::CredentialRead(message)))?;
    let mut projects = state.quota_projects.lock().await;
    if let Some(prior) = pending.replace(session_id.clone()) {
        projects.remove(&prior);
    }
    if let Some(project) = body_quota_project(&body) {
        projects.insert(session_id.clone(), project);
    }
    Ok(Json(json!({
        "session_id": session_id,
        "authorization_url": authorization_url,
    })))
}

/// `DELETE /api/gpu/lanes/colab/login` — abandon a pending sign-in.
///
/// The session store retires the attempt and frees its loopback port; nothing is stored.
async fn login_cancel(
    State(state): State<ColabState>,
    Query(query): Query<LoginAttempt>,
) -> Json<Value> {
    let mut pending = state.pending_login.lock().await;
    let session_id = query.session_id.or_else(|| pending.clone());
    let cancelled = match (&state.oauth_sessions, session_id) {
        (Some(sessions), Some(id)) => {
            let cancelled = sessions.cancel(&id, COLAB_LOGIN_PROVIDER).await;
            if cancelled {
                if pending.as_deref() == Some(&id) {
                    *pending = None;
                }
                state.quota_projects.lock().await.remove(&id);
            }
            cancelled
        }
        _ => false,
    };
    Json(json!({"cancelled": cancelled}))
}

#[derive(serde::Deserialize)]
struct LoginAttempt {
    session_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct LoginRedirect {
    session_id: String,
    url: String,
}

async fn login_redirect(
    State(state): State<ColabState>,
    Json(body): Json<LoginRedirect>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let sessions = state.oauth_sessions.as_ref().ok_or_else(|| {
        ColabError::NoCredential("Colab browser sign-in is unavailable".to_owned())
    })?;
    sessions
        .submit_redirect(&body.session_id, COLAB_LOGIN_PROVIDER, &body.url)
        .await
        .map_err(ColabError::Bad)?;
    Ok(Json(json!({"accepted": true})))
}

/// `POST /api/gpu/lanes/colab/login/complete` — finish the sign-in and store the grant.
///
/// Blocks until the browser comes back (or the attempt expires), exchanges the code through the
/// platform, resolves the account identity, and writes the grant document to the lane's vault
/// id. The answer carries the lane's own verdict — the same shape `GET /api/gpu/lanes/colab`
/// reports — and never a token.
///
/// The same outcome is available without blocking through
/// `GET /api/gpu/lanes/colab/login/status?session_id=…`, which reads the same internal state;
/// a caller that loses this response (a dropped fetch, a restart) polls instead of re-running
/// the sign-in. The body may carry `quota_project` (and `session_id`); a project recorded at
/// `POST .../login` time is used when the body does not repeat one.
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
    let body_project = body_quota_project(&body);
    let (identity, operator_project) =
        finish_login(&state, sessions, &session_id, body_project).await?;
    let lane = lane_oauth_state(&state).await;
    Ok(Json(login_done_payload(
        &identity,
        lane,
        operator_project.as_deref(),
    )))
}

/// Drive one sign-in the rest of the way home: exchange the parked callback's code, resolve
/// the identity, store the grant, and retire the attempt.
///
/// The one internal state both completion paths share — the blocking route and the status
/// poll both end here, which is what keeps their answers from drifting apart. `project` is
/// the operator's choice when they made one (this body, or the start call's recorded one);
/// `None` stores Google's published colab-cli project and is reported as such, which is what
/// [`login_done_payload`] hangs its explanatory note on. `Ok`'s second field is the operator
/// project actually used, `None` when the default went in.
async fn finish_login(
    state: &ColabState,
    sessions: &Arc<mr_core::oauth::session::OAuthSessions>,
    session_id: &str,
    body_project: Option<String>,
) -> Result<(mr_core::oauth::AccountIdentity, Option<String>), ColabError> {
    let (tokens, identity) = sessions
        .finish_browser(session_id, COLAB_LOGIN_PROVIDER)
        .await
        .map_err(ColabError::CredentialRead)?;
    let recorded = state.quota_projects.lock().await.get(session_id).cloned();
    let automatic_project = automatic_colab_project(&identity.id);
    let mut operator_project = body_project.or(recorded);
    if let (None, Some(vault)) = (&operator_project, &state.vault) {
        if let Ok(saved) = read_grant_document(vault, &state.credential_id).await {
            if saved.automatic_project.as_deref() == Some(&automatic_project)
                && saved.quota_project() != COLAB_QUOTA_PROJECT
            {
                operator_project = saved.quota_project;
            }
        }
    }
    // The published client identity the exchange used; the refresh path needs both fields.
    let document = ColabGrantDocument {
        client_id: Some(mr_core::published::COLAB_CLI_CLIENT_ID.to_owned()),
        client_secret: Some(mr_core::published::COLAB_CLI_CLIENT_SECRET.to_owned()),
        refresh_token: tokens.refresh_token,
        access_token: Some(tokens.access_token),
        expires_at: Some(tokens.expires_at.0),
        scopes: tokens.scopes,
        automatic_project: Some(automatic_project),
        // The login records whichever project it was given: the operator's when one was
        // supplied, Google's published colab-cli project otherwise — what the header falls
        // back to anyway. Setting the field explicitly makes it discoverable in the stored
        // grant and editable in place.
        quota_project: Some(
            operator_project
                .clone()
                .unwrap_or_else(|| COLAB_QUOTA_PROJECT.to_owned()),
        ),
    };
    let writer = state.clone();
    let id = session_id.to_owned();
    sessions
        .commit(session_id, COLAB_LOGIN_PROVIDER, async move {
            writer.store_grant(&document).await?;
            let mut pending = writer.pending_login.lock().await;
            if pending.as_deref() == Some(id.as_str()) {
                *pending = None;
            }
            writer.quota_projects.lock().await.remove(&id);
            Ok::<(), ColabError>(())
        })
        .await
        .map_err(ColabError::CredentialRead)??;
    Ok((identity, operator_project))
}

/// `GET /api/gpu/lanes/colab/login/status?session_id=…` — poll a sign-in without blocking.
///
/// The blocking completion above owns the happy path but owns a failure mode too: a dropped
/// fetch, a laptop asleep at the wrong moment, or a panel reload strands the caller with no way
/// to learn what happened to the sign-in it started. This route answers from the session
/// store's status map instead of waiting:
///
/// * `{"state":"pending", ...}` — the attempt is live; `retry_after_seconds` is a courtesy
///   hint, the TTL is ten minutes.
/// * `{"state":"done", ...}` — the exact payload the blocking completion returns (account,
///   prefill suggestions, lane verdict). The grant is *not* stored by this route; a caller that
///   sees `done` here arrived after the blocking call stored it, or should call the blocking
///   completion to store it — the session stays alive until the grant is stored.
/// * `{"state":"error", ...}` — the attempt failed; `error` carries the reason.
/// * `{"state":"unknown"}` — no such session in this process (never started, already
///   acknowledged, or past its TTL). A 404 would be equally honest; a 200 with a state the
///   panel can branch on was chosen so one code path renders every answer.
async fn login_status(
    State(state): State<ColabState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let Some(sessions) = state.oauth_sessions.as_ref() else {
        return Err(ColabError::NoCredential(
            "the Colab lane was not wired for browser login on this deployment; paste a grant with the Add account window instead"
                .to_owned(),
        )
        .into());
    };
    let Some(session_id) = params.get("session_id").filter(|s| !s.is_empty()) else {
        return Err(ColabError::Bad(
            "the query needs a session_id: the value POST /api/gpu/lanes/colab/login returned"
                .to_owned(),
        )
        .into());
    };
    match sessions.login_status(session_id).await {
        None => Ok(Json(
            json!({ "state": "unknown", "session_id": session_id }),
        )),
        Some(mr_core::oauth::session::SessionStatus::Pending) => {
            // The browser may have come back without the blocking completion ever being
            // called — that is the exact case polling exists for. Finish the sign-in here
            // (same helper, so the same storing and acknowledging happen), and report the
            // outcome: a parked callback plus an exchange that fails is an `error`, not a
            // `pending` the panel would poll forever.
            if sessions
                .callback_parked(session_id, COLAB_LOGIN_PROVIDER)
                .await
            {
                return match finish_login(&state, sessions, session_id, None).await {
                    Ok((identity, operator_project)) => {
                        let lane = lane_oauth_state(&state).await;
                        Ok(Json(login_done_payload(
                            &identity,
                            lane,
                            operator_project.as_deref(),
                        )))
                    }
                    Err(error) => Ok(Json(json!({
                        "state": "error",
                        "session_id": session_id,
                        "error": error.to_string(),
                    }))),
                };
            }
            Ok(Json(login_pending_payload(2)))
        }
        Some(mr_core::oauth::session::SessionStatus::Failed(message)) => Ok(Json(json!({
            "state": "error",
            "session_id": session_id,
            "error": message,
        }))),
        Some(mr_core::oauth::session::SessionStatus::Done(identity)) => {
            // Same shape as the blocking completion, so the panel renders either with one code
            // path. The recorded project at this point is whatever the start call was given —
            // the blocking completion is what consumes it — so a poll that arrives before that
            // completion still reports which project a completion would store.
            let project = state.quota_projects.lock().await.get(session_id).cloned();
            let lane = lane_oauth_state(&state).await;
            let stored = project.as_deref();
            Ok(Json(login_done_payload(&identity, lane, stored)))
        }
    }
}

/// The error shape the login handlers answer with: the lane's own error codes, mapped onto the
/// HTTP statuses every other route here uses.
#[derive(Debug)]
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
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/runtimespecs"));
    let payload = google_call(&state, &request, false).await?;
    let specs = parse_runtime_specs(&payload);
    Ok(Json(json!({ "specs": specs })))
}

/// `GET /api/gpu/lanes/colab/runtimes` — the account's runtimes, summarized.
///
/// `connectionInfo` is reduced to a boolean; the proxy token never reaches a response.
async fn list_runtimes(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/runtimes"));
    let payload = google_call(&state, &request, false).await?;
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
    let body_bytes = serde_json::to_vec(&serialize_runtime_spec(&spec))
        .map_err(|e| ColabError::Internal(format!("cannot serialize the runtime body: {e}")))?;
    let request = ColabRequest {
        method: "POST",
        path: format!("{COLAB_API_ROOT}/v1beta/runtimes"),
        query: vec![("requestId".to_owned(), Uuid::new_v4().to_string())],
        body: body_bytes,
    };
    let payload = google_call(&state, &request, true).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/runtimes/{id}` — one runtime, summarized.
async fn get_runtime(
    State(state): State<ColabState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(runtime_path(&id));
    let payload = google_call(&state, &request, false).await?;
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
    let request = ColabRequest {
        method: "DELETE",
        path: runtime_path(&id),
        query: vec![("requestId".to_owned(), Uuid::new_v4().to_string())],
        body: Vec::new(),
    };
    let payload = google_call(&state, &request, true).await?;
    Ok(Json(payload))
}

/// `GET /api/gpu/lanes/colab/subscription` — the account's subscription, verbatim.
///
/// This is the closest the documented API comes to a billing read; it does **not** expose
/// remaining compute units, and the module does not pretend otherwise.
async fn subscription(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/subscription"));
    let payload = google_call(&state, &request, false).await?;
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
    let request = ColabRequest::get(operation_path(&name));
    let payload = google_call(&state, &request, false).await?;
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
    let payload = google_call(&state, &request, false).await?;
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
    let remote_path = format!("manarouter_{}.py", &id[..8.min(id.len())]);
    let ctx = SessionContext {
        connection,
        runtime: request.runtime.clone(),
        remote_path: Some(remote_path.clone()),
    };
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
                    remote_path: None,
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
    let request = ColabRequest::get(runtime_path(id));
    google_call(state, &request, false).await
}
// ---------------------------------------------------------------------------
// Tests — offline only: no Google call, no network, no real credential anywhere
// ---------------------------------------------------------------------------

#[cfg(test)]
mod jupyter_executor_tests {
    use super::*;
    use axum::{
        body::Bytes,
        http::{HeaderMap, StatusCode},
        routing::{delete, get, post, put},
    };
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    #[tokio::test]
    async fn jupyter_executor_rest_lifecycle_directly() {
        let app = Router::new()
            .route(
                "/api/contents/{path}",
                put(|headers: HeaderMap, _body: Bytes| async move {
                    assert_eq!(
                        headers
                            .get("x-colab-runtime-proxy-token")
                            .and_then(|v| v.to_str().ok()),
                        Some("tok-123")
                    );
                    (StatusCode::CREATED, Json(json!({ "ok": true })))
                }),
            )
            .route(
                "/api/kernels",
                post(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers
                            .get("x-colab-runtime-proxy-token")
                            .and_then(|v| v.to_str().ok()),
                        Some("tok-123")
                    );
                    (StatusCode::CREATED, Json(json!({ "id": "kern-42" })))
                }),
            )
            .route(
                "/files/{path}",
                get(|| async { (StatusCode::OK, b"artifact-bytes".to_vec()) }),
            )
            .route(
                "/api/kernels/{id}",
                delete(|| async { StatusCode::NO_CONTENT }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ctx = SessionContext {
            connection: ConnectionInfo {
                url: format!("http://{addr}"),
                proxy_token: "tok-123".to_owned(),
                expire_time: None,
            },
            runtime: "runtimes/rt-1".to_owned(),
            remote_path: Some("manarouter_test.py".to_owned()),
        };

        let exec = JupyterRuntimeExecutor;
        exec.upload_script(&ctx, "manarouter_test.py", "print('ok')")
            .await
            .unwrap();
        let kernel_id = exec.start_kernel(&ctx).await.unwrap();
        assert_eq!(kernel_id, "kern-42");
        let data = exec.fetch_file(&ctx, "out.bin").await.unwrap();
        assert_eq!(data, b"artifact-bytes");
        exec.delete_kernel(&ctx, &kernel_id).await.unwrap();
    }

    #[tokio::test]
    async fn jupyter_executor_ws_execute_succeeds_on_idle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = {
                #[allow(clippy::result_large_err)]
                let callback = |req: &http::Request<()>, resp| {
                    assert_eq!(
                        req.headers()
                            .get("x-colab-runtime-proxy-token")
                            .and_then(|v| v.to_str().ok()),
                        Some("tok-ws")
                    );
                    assert_eq!(req.uri().path(), "/api/kernels/kern-9/channels");
                    Ok(resp)
                };
                tokio_tungstenite::accept_hdr_async(stream, callback)
                    .await
                    .unwrap()
            };
            if let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let msg_id = req["header"]["msg_id"].as_str().unwrap().to_owned();
                let reply = json!({
                    "header": { "msg_type": "execute_reply" },
                    "parent_header": { "msg_id": msg_id },
                    "msg_type": "execute_reply",
                    "content": { "status": "ok" },
                });
                let idle = json!({
                    "header": { "msg_type": "status" },
                    "parent_header": { "msg_id": msg_id },
                    "msg_type": "status",
                    "content": { "execution_state": "idle" },
                });
                ws.send(WsMessage::Text(reply.to_string().into()))
                    .await
                    .unwrap();
                ws.send(WsMessage::Text(idle.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let ctx = SessionContext {
            connection: ConnectionInfo {
                url: format!("http://{addr}"),
                proxy_token: "tok-ws".to_owned(),
                expire_time: None,
            },
            runtime: "runtimes/rt-ws".to_owned(),
            remote_path: Some("manarouter_ws.py".to_owned()),
        };

        JupyterRuntimeExecutor
            .execute(&ctx, "kern-9")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn jupyter_executor_ws_execute_reports_kernel_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let msg_id = req["header"]["msg_id"].as_str().unwrap().to_owned();
                let err = json!({
                    "header": { "msg_type": "error" },
                    "parent_header": { "msg_id": msg_id },
                    "msg_type": "error",
                    "content": { "ename": "RuntimeError", "evalue": "boom" },
                });
                let idle = json!({
                    "header": { "msg_type": "status" },
                    "parent_header": { "msg_id": msg_id },
                    "msg_type": "status",
                    "content": { "execution_state": "idle" },
                });
                ws.send(WsMessage::Text(err.to_string().into()))
                    .await
                    .unwrap();
                ws.send(WsMessage::Text(idle.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let ctx = SessionContext {
            connection: ConnectionInfo {
                url: format!("http://{addr}"),
                proxy_token: "tok-err".to_owned(),
                expire_time: None,
            },
            runtime: "runtimes/rt-err".to_owned(),
            remote_path: Some("manarouter_err.py".to_owned()),
        };

        let err = JupyterRuntimeExecutor
            .execute(&ctx, "kern-err")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("RuntimeError: boom"), "{err}");
    }
}
