mod cloud;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::api::{error_body, sync_client, JsonBody};
use crate::state::AppState;

pub const COLAB_API_ROOT: &str = "https://colaboratory.googleapis.com";
pub const COLAB_SCOPE_FULL: &str = "https://www.googleapis.com/auth/colaboratory";
pub const COLAB_SCOPE_READONLY: &str = "https://www.googleapis.com/auth/colaboratory.readonly";

const COLAB_QUOTA_PROJECT: &str = "1014160490159";
const USER_PROJECT_DENIED_MARKER: &str = "does not have required permission to use project";
pub const COLAB_CREDENTIAL_ID: &str = "colab:oauth";
pub const MAX_CHUNK_BYTES: usize = 50 * 1024 * 1024;
pub const SERVING_REFUSAL_REASON: &str = "no_documented_ingress";
pub const SERVING_REFUSAL_EXPLANATION: &str = "the consumer Colab API creates runtimes with no public ingress; connectionInfo.url is reachable only through the proxy token issued to the creating session, so Manarouter cannot accept inference traffic it cannot route to";
const UPSTREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const ACCESS_TOKEN_LEAD: std::time::Duration = std::time::Duration::from_secs(300);
const COLAB_RELOGIN_HINT: &str = "open the panel's GPU rentals tab, choose Add account, pick Google Colab and press \"Sign in with Google\" (or POST /api/gpu/lanes/colab/login and then /login/complete); a pasted access token expires within the hour and cannot renew itself";
const QUOTA_PROJECT_NOTE: &str = "Colab API calls need a Google Cloud quota project.";
const COLAB_LOGIN_PROVIDER: &str = "colab-lane";

fn scope_satisfies(present: &[String], required: &str, write: bool) -> bool {
    present.iter().any(|s| s == required)
        || (!write && present.iter().any(|s| s == COLAB_SCOPE_FULL))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadKind {
    Finetune,
    Custom,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finetune => "finetune",
            Self::Custom => "custom",
        }
    }

    pub const ALL: [&'static str; 2] = ["finetune", "custom"];
}

#[derive(Debug)]
pub enum ColabError {
    NoCredential(String),
    CredentialRead(String),
    ScopeInsufficient {
        required: &'static str,
        present: Vec<String>,
    },
    QuotaProjectDenied {
        project: String,
    },
    RuntimeNotConnected(String),
    Jupyter(String),
    Upstream(u16, String),
    Timeout(String),
    JobNotFound(String),
    ServingRefused,
    Bad(String),
    Internal(String),
}

impl std::fmt::Display for ColabError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCredential(m)
            | Self::CredentialRead(m)
            | Self::RuntimeNotConnected(m)
            | Self::Timeout(m)
            | Self::JobNotFound(m)
            | Self::Bad(m) => write!(f, "{m}"),
            Self::ScopeInsufficient { required, .. } => {
                write!(f, "the credential lacks the scope `{required}`")
            }
            Self::QuotaProjectDenied { project } => write!(
                f,
                "Google refused quota project `{project}`. Enable the Colab API in a Cloud project your Google account can use, then choose Quota project beside the Colab account in GPU rentals and save the project ID."
            ),
            Self::Jupyter(m) => write!(f, "the runtime's Jupyter server refused: {m}"),
            Self::Upstream(status, m) => write!(f, "Colab answered {status}: {m}"),
            Self::ServingRefused => write!(f, "{SERVING_REFUSAL_EXPLANATION}"),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for ColabError {}

impl ColabError {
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

pub(super) type ColabResult<T> = Result<T, ColabError>;

#[derive(Clone)]
pub struct OAuthGrant {
    pub access_token: String,
    pub scopes: Vec<String>,
    pub can_refresh: bool,
    pub quota_project: String,
    pub automatic_project: Option<String>,
}

impl std::fmt::Debug for OAuthGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthGrant")
            .field("access_token", &"<redacted>")
            .field("scopes", &self.scopes)
            .field("can_refresh", &self.can_refresh)
            .finish()
    }
}

#[async_trait::async_trait]
pub trait CredentialResolver: Send + Sync {
    async fn resolve(&self, write: bool) -> Result<OAuthGrant, ColabError>;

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

fn tail_of(token: &str) -> &str {
    let start = token.len().saturating_sub(4);
    &token[start..]
}

pub struct NoCredentialResolver;

#[async_trait::async_trait]
impl CredentialResolver for NoCredentialResolver {
    async fn resolve(&self, _write: bool) -> Result<OAuthGrant, ColabError> {
        Err(ColabError::NoCredential(
            "no Colab OAuth credential is configured; store the grant in the vault (or wire a resolver) before calling this lane".to_owned(),
        ))
    }
}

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
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub quota_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_project: Option<String>,
}

impl ColabGrantDocument {
    pub fn quota_project(&self) -> &str {
        self.quota_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(COLAB_QUOTA_PROJECT)
    }
}

pub(crate) fn grant_field_problem(field: &str, value: &Value) -> Option<String> {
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
    if document
        .client_id
        .as_deref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(ColabError::Bad(
            "the grant field `client_id` is present but empty; omit it instead".to_owned(),
        ));
    }
    Ok(())
}

pub fn grant_document_field_problems(document: &ColabGrantDocument) -> Option<String> {
    let mut problems: Vec<String> = Vec::new();
    for (name, value) in [
        ("client_id", &document.client_id),
        ("client_secret", &document.client_secret),
        ("refresh_token", &document.refresh_token),
        ("access_token", &document.access_token),
    ] {
        if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
            problems.push(format!(
                "the grant field `{name}` is present but empty; omit it instead, so the lane can tell an absent field from a blank one"
            ));
        }
    }
    if document.expires_at.is_some_and(|expires_at| expires_at < 0) {
        problems.push(
            "the grant field `expires_at` must be a count of milliseconds since the Unix epoch, not a negative number"
                .to_owned(),
        );
    }
    if document.scopes.iter().any(|scope| scope.trim().is_empty()) {
        problems.push(
            "the grant field `scopes` must be a list of scope URLs, and none of them may be blank"
                .to_owned(),
        );
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

pub(crate) async fn lane_oauth_state(state: &ColabState) -> Value {
    match state.resolver.resolve(false).await {
        Ok(grant) => json!({
            "state": "ready",
            "credential_id": state.credential_id,
            "can_refresh": grant.can_refresh,
            "scopes": grant.scopes,
        }),
        Err(ColabError::NoCredential(_)) => json!({
            "state": "needs_oauth",
            "credential_id": state.credential_id,
            "help": format!(
                "store the OAuth grant in the vault (id `{}`) or wire a CredentialResolver; no default client is embedded",
                state.credential_id,
            ),
        }),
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

pub struct VaultCredentialResolver {
    vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: String,
    transport: Option<Arc<dyn mr_core::oauth::flow::OAuthHttp>>,
}

impl VaultCredentialResolver {
    pub fn new(vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>) -> Self {
        Self::with_id(vault, COLAB_CREDENTIAL_ID.to_owned())
    }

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

    pub fn with_transport(mut self, transport: Arc<dyn mr_core::oauth::flow::OAuthHttp>) -> Self {
        self.transport = Some(transport);
        self
    }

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

    pub(crate) async fn repair_after_unauthorized(
        &self,
        rejected: &str,
        write: bool,
    ) -> Result<OAuthGrant, ColabError> {
        let mut document = read_grant_document(&self.vault, &self.credential_id).await?;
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

async fn write_grant_document(
    vault: &Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    credential_id: &str,
    document: &ColabGrantDocument,
) -> Result<(), ColabError> {
    let text = serde_json::to_string(document).map_err(|e| {
        ColabError::CredentialRead(format!("the grant document could not be serialised: {e}"))
    })?;
    let mut handle = vault.lock().await;
    handle.put_and_flush(credential_id, &text).map_err(|e| {
        ColabError::CredentialRead(format!(
            "the OAuth grant could not be written to the vault: {e}"
        ))
    })
}

fn relogin_required(detail: impl std::fmt::Display) -> ColabError {
    ColabError::CredentialRead(format!(
        "{detail}; re-run the Colab login: {COLAB_RELOGIN_HINT}"
    ))
}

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

fn access_token_expired(document: &ColabGrantDocument, now_ms: i64) -> bool {
    document
        .expires_at
        .is_some_and(|expires_at| expires_at.saturating_sub(ACCESS_TOKEN_LEAD.as_millis() as i64) <= now_ms)
}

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
            if mr_core::oauth::refresh::is_permanent(&error) {
                relogin_required(format!("the Colab refresh was rejected: {error}"))
            } else {
                ColabError::CredentialRead(format!("the Colab refresh failed: {error}"))
            }
        })?;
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

#[derive(Clone)]
pub struct ColabState {
    resolver: Arc<dyn CredentialResolver>,
    credential_id: String,
    jobs: Arc<tokio::sync::RwLock<BTreeMap<String, JobRecord>>>,
    executor: Arc<dyn RuntimeExecutor>,
    oauth_sessions: Option<Arc<mr_core::oauth::session::OAuthSessions>>,
    vault: Option<Arc<tokio::sync::Mutex<mr_core::secret::Vault>>>,
    pending_login: Arc<tokio::sync::Mutex<Option<String>>>,
    quota_projects: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    login_platform: Option<&'static dyn mr_core::oauth::OAuthPlatform>,
}

impl std::fmt::Debug for ColabState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
    pub fn new() -> Self {
        Self {
            resolver: Arc::new(NoCredentialResolver),
            credential_id: COLAB_CREDENTIAL_ID.to_owned(),
            jobs: Arc::new(tokio::sync::RwLock::new(BTreeMap::new())),
            executor: Arc::new(NullRuntimeExecutor),
            oauth_sessions: None,
            vault: None,
            pending_login: Arc::new(tokio::sync::Mutex::new(None)),
            quota_projects: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            login_platform: None,
        }
    }

    pub fn with_resolver(mut self, resolver: Arc<dyn CredentialResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    pub fn with_vault_resolver(vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>) -> Self {
        Self::new()
            .with_resolver(Arc::new(VaultCredentialResolver::new(vault)))
            .with_executor(Arc::new(JupyterRuntimeExecutor))
    }

    pub fn with_credential_id(mut self, credential_id: String) -> Self {
        self.credential_id = credential_id;
        self
    }

    pub fn with_executor(mut self, executor: Arc<dyn RuntimeExecutor>) -> Self {
        self.executor = executor;
        self
    }

    fn login_platform(&self) -> &'static dyn mr_core::oauth::OAuthPlatform {
        self.login_platform.unwrap_or_else(|| {
            mr_core::oauth::platform("colab").expect("the colab platform is registered")
        })
    }

    pub fn with_login(
        mut self,
        oauth_sessions: Arc<mr_core::oauth::session::OAuthSessions>,
        vault: Arc<tokio::sync::Mutex<mr_core::secret::Vault>>,
    ) -> Self {
        self.oauth_sessions = Some(oauth_sessions);
        self.vault = Some(vault);
        self
    }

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
        write_grant_document(vault, &self.credential_id, document).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRuntimeRequest {
    pub key: String,
    pub variant: String,
    pub accelerator: String,
    pub shape: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeSpec {
    pub key: String,
    pub variant: String,
    pub accelerator: String,
    pub shape: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible: Option<bool>,
}

impl RuntimeSpec {
    pub fn to_request(&self) -> CreateRuntimeRequest {
        CreateRuntimeRequest {
            key: self.key.clone(),
            variant: self.variant.clone(),
            accelerator: self.accelerator.clone(),
            shape: self.shape.clone(),
        }
    }
}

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

pub fn parse_runtime_specs(payload: &Value) -> Vec<RuntimeSpec> {
    payload
        .get("runtimeSpecs")
        .and_then(Value::as_array)
        .map(|specs| specs.iter().filter_map(parse_runtime_spec).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSummary {
    pub name: String,
    pub id: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<RuntimeSpec>,
    pub connected: bool,
}

pub fn summarize_runtime(resource: &Value) -> Option<RuntimeSummary> {
    let name = resource.get("name")?.as_str()?.to_owned();
    let id = name.rsplit('/').next().unwrap_or(&name).to_owned();
    let state = resource
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("STATE_UNSPECIFIED")
        .to_owned();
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

#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub url: String,
    pub proxy_token: String,
    pub expire_time: Option<String>,
}

impl ConnectionInfo {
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

    pub fn expired(&self) -> Option<bool> {
        let raw = self.expire_time.as_deref()?;
        let when = time::OffsetDateTime::parse(raw, &Rfc3339).ok()?;
        Some(when <= time::OffsetDateTime::now_utc())
    }

    pub fn jupyter_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("X-Colab-Runtime-Proxy-Token", self.proxy_token.clone()),
            ("Authorization", format!("Bearer {}", self.proxy_token)),
        ]
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionRequest {
    pub workload: WorkloadKind,
    pub runtime: String,
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub script_base64: Option<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub finetune_id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub ts: i64,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobRecord {
    pub id: String,
    pub workload: WorkloadKind,
    pub runtime: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_id: Option<String>,
    pub output_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub events: Vec<JobEvent>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl JobRecord {
    fn new(id: String, workload: WorkloadKind, runtime: String, output_paths: Vec<String>) -> Self {
        let ts = mr_core::ids::now_millis();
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
        let ts = mr_core::ids::now_millis();
        self.state = state.to_owned();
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

fn is_terminal(state: &str) -> bool {
    state == "completed" || state == "failed"
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub connection: ConnectionInfo,
    pub runtime: String,
    pub remote_path: Option<String>,
}

#[async_trait::async_trait]
pub trait RuntimeExecutor: Send + Sync {
    async fn start_kernel(&self, ctx: &SessionContext) -> Result<String, ColabError>;
    async fn upload_script(
        &self,
        ctx: &SessionContext,
        remote_path: &str,
        script: &str,
    ) -> Result<(), ColabError>;
    async fn execute(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError>;
    async fn fetch_file(&self, ctx: &SessionContext, path: &str) -> Result<Vec<u8>, ColabError>;
    async fn delete_kernel(&self, ctx: &SessionContext, kernel_id: &str) -> Result<(), ColabError>;
}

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
    let request = builder
        .body(http_body_util::Full::new(bytes::Bytes::from(
            body.unwrap_or_default(),
        )))
        .map_err(|e| ColabError::Jupyter(format!("cannot build Jupyter request: {e}")))?;
    let response = tokio::time::timeout(UPSTREAM_TIMEOUT, sync_client().request(request))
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
        let body = serde_json::to_vec(&json!({
            "type": "file",
            "format": "base64",
            "content": encoded,
        }))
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

pub fn runtime_path(id: &str) -> String {
    format!("{COLAB_API_ROOT}/v1beta/runtimes/{}", encode_segment(id))
}

pub fn operation_path(name: &str) -> String {
    let name = name
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("{COLAB_API_ROOT}/v1/operations/{name}")
}

fn encode_segment(segment: &str) -> String {
    if segment.chars().all(|ch| ch == '.') {
        return segment.replace('.', "%2E");
    }
    urlencoding::encode(segment).into_owned()
}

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
            .header("x-goog-user-project", grant.quota_project.clone())
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                self.body.clone(),
            )))
            .map_err(|e| ColabError::Internal(format!("cannot build the upstream request: {e}")))
    }
}

fn is_credential_refusal(error: &ColabError) -> bool {
    matches!(error, ColabError::Upstream(401, _))
}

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

fn quota_project_from_message(message: &str) -> Option<String> {
    let tail = message
        .split(USER_PROJECT_DENIED_MARKER)
        .nth(1)?
        .trim_start();
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

async fn call_google(
    request: http::Request<http_body_util::Full<bytes::Bytes>>,
) -> ColabResult<Value> {
    let response = match tokio::time::timeout(UPSTREAM_TIMEOUT, sync_client().request(request)).await
    {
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
        if let Some(project) = quota_project_refusal(status, &body) {
            return Err(ColabError::QuotaProjectDenied { project });
        }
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

async fn google_call(
    state: &ColabState,
    request: &ColabRequest,
    write: bool,
) -> ColabResult<Value> {
    let first = state.resolver.resolve(write).await?;
    match call_google(request.build(&first)?).await {
        Ok(payload) => Ok(payload),
        Err(error) if is_credential_refusal(&error) => {
            let repaired = state
                .resolver
                .refresh_after_rejection(&first.access_token, write)
                .await?;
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

fn require_login_sessions(
    state: &ColabState,
) -> ColabResult<&Arc<mr_core::oauth::session::OAuthSessions>> {
    state.oauth_sessions.as_ref().ok_or_else(|| {
        ColabError::NoCredential(
            "the Colab lane was not wired for browser login on this deployment; paste a grant with the Add account window instead"
                .to_owned(),
        )
    })
}

fn body_quota_project(body: &Option<Json<Value>>) -> Option<String> {
    body.as_ref()
        .and_then(|Json(value)| value.get("quota_project"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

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

fn automatic_colab_project(account_id: &str) -> String {
    let hash = crate::api::sha256_hex(&format!("manarouter-colab-project:{account_id}"));
    format!("manarouter-colab-{}", &hash[..13])
}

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

fn login_pending_payload(retry_after_seconds: u64) -> Value {
    json!({
        "state": "pending",
        "retry_after_seconds": retry_after_seconds,
    })
}

async fn login_start(
    State(state): State<ColabState>,
    body: Option<Json<Value>>,
) -> ColabResult<Json<Value>> {
    let sessions = require_login_sessions(&state)?;
    let mut pending = state.pending_login.lock().await;
    let (session_id, authorization_url) = sessions
        .start_browser(state.login_platform(), COLAB_LOGIN_PROVIDER.to_owned())
        .await
        .map_err(ColabError::CredentialRead)?;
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

#[derive(Deserialize)]
struct LoginAttempt {
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct LoginRedirect {
    session_id: String,
    url: String,
}

async fn login_redirect(
    State(state): State<ColabState>,
    Json(body): Json<LoginRedirect>,
) -> ColabResult<Json<Value>> {
    let sessions = state.oauth_sessions.as_ref().ok_or_else(|| {
        ColabError::NoCredential("Colab browser sign-in is unavailable".to_owned())
    })?;
    sessions
        .submit_redirect(&body.session_id, COLAB_LOGIN_PROVIDER, &body.url)
        .await
        .map_err(ColabError::Bad)?;
    Ok(Json(json!({"accepted": true})))
}

async fn login_complete(
    State(state): State<ColabState>,
    body: Option<Json<Value>>,
) -> ColabResult<Json<Value>> {
    let sessions = require_login_sessions(&state)?;
    let named = body
        .as_ref()
        .and_then(|Json(value)| value.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let session_id = match named {
        Some(id) => id,
        None => state.pending_login.lock().await.clone().ok_or_else(|| {
            ColabError::NoCredential(
                "no Colab sign-in is waiting; start one with POST /api/gpu/lanes/colab/login first"
                    .to_owned(),
            )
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
    let document = ColabGrantDocument {
        client_id: Some(mr_core::published::COLAB_CLI_CLIENT_ID.to_owned()),
        client_secret: Some(mr_core::published::COLAB_CLI_CLIENT_SECRET.to_owned()),
        refresh_token: tokens.refresh_token,
        access_token: Some(tokens.access_token),
        expires_at: Some(tokens.expires_at.0),
        scopes: tokens.scopes,
        automatic_project: Some(automatic_project),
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

async fn login_status(
    State(state): State<ColabState>,
    Query(params): Query<HashMap<String, String>>,
) -> ColabResult<Json<Value>> {
    let sessions = require_login_sessions(&state)?;
    let Some(session_id) = params.get("session_id").filter(|s| !s.is_empty()) else {
        return Err(ColabError::Bad(
            "the query needs a session_id: the value POST /api/gpu/lanes/colab/login returned"
                .to_owned(),
        ));
    };
    match sessions.login_status(session_id).await {
        None => Ok(Json(
            json!({ "state": "unknown", "session_id": session_id }),
        )),
        Some(mr_core::oauth::session::SessionStatus::Pending) => {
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
            let project = state.quota_projects.lock().await.get(session_id).cloned();
            let lane = lane_oauth_state(&state).await;
            Ok(Json(login_done_payload(
                &identity,
                lane,
                project.as_deref(),
            )))
        }
    }
}

async fn status(State(state): State<ColabState>) -> Json<Value> {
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

async fn specs(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/runtimespecs"));
    let payload = google_call(&state, &request, false).await?;
    Ok(Json(json!({ "specs": parse_runtime_specs(&payload) })))
}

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
    Ok(Json(google_call(&state, &request, true).await?))
}

async fn get_runtime(
    State(state): State<ColabState>,
    Path(id): Path<String>,
) -> ColabResult<Json<Value>> {
    let payload = fetch_runtime_resource(&state, &id).await?;
    let summary = summarize_runtime(&payload).ok_or_else(|| {
        ColabError::Upstream(200, "the runtime resource carries no name".to_owned())
    })?;
    Ok(Json(serde_json::to_value(summary).unwrap_or(Value::Null)))
}

async fn delete_runtime(
    State(state): State<ColabState>,
    Path(id): Path<String>,
) -> ColabResult<Json<Value>> {
    let request = ColabRequest {
        method: "DELETE",
        path: runtime_path(&id),
        query: vec![("requestId".to_owned(), Uuid::new_v4().to_string())],
        body: Vec::new(),
    };
    Ok(Json(google_call(&state, &request, true).await?))
}

async fn subscription(State(state): State<ColabState>) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(format!("{COLAB_API_ROOT}/v1beta/subscription"));
    Ok(Json(google_call(&state, &request, false).await?))
}

async fn operation(
    State(state): State<ColabState>,
    Path(name): Path<String>,
) -> ColabResult<Json<Value>> {
    let request = ColabRequest::get(operation_path(&name));
    Ok(Json(google_call(&state, &request, false).await?))
}

async fn operation_wait(
    State(state): State<ColabState>,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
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
    Ok(Json(google_call(&state, &request, false).await?))
}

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
    state.jobs.write().await.insert(id, record.clone());
    match outcome {
        Ok(()) => Ok(Json(serde_json::to_value(&record).unwrap_or(Value::Null))),
        Err(e) => Err(e),
    }
}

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
        let bytes = state
            .executor
            .fetch_file(ctx, path)
            .await
            .map_err(|e| ColabError::Jupyter(format!("output {path}: {e}")))?;
        outputs.insert(
            path.clone(),
            json!({ "size": bytes.len(), "encoding": "base64" }),
        );
    }
    record.outputs = Some(Value::Object(outputs));
    record.transition("completed", None);
    Ok(())
}

async fn list_sessions(State(state): State<ColabState>) -> Json<Value> {
    let jobs = state.jobs.read().await;
    let records: Vec<&JobRecord> = jobs.values().collect();
    Json(json!({ "jobs": records }))
}

async fn get_session(
    State(state): State<ColabState>,
    Path(id): Path<String>,
) -> ColabResult<Json<Value>> {
    let jobs = state.jobs.read().await;
    let record = jobs
        .get(&id)
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
    Ok(Json(serde_json::to_value(record).unwrap_or(Value::Null)))
}

async fn delete_session(
    State(state): State<ColabState>,
    Path(id): Path<String>,
) -> ColabResult<Json<Value>> {
    let record = state
        .jobs
        .write()
        .await
        .remove(&id)
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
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

async fn wait_session(
    State(state): State<ColabState>,
    Path(id): Path<String>,
) -> ColabResult<Json<Value>> {
    let jobs = state.jobs.read().await;
    let record = jobs
        .get(&id)
        .ok_or_else(|| ColabError::JobNotFound(format!("no job `{id}` in this lane's registry")))?;
    if !is_terminal(&record.state) {
        return Err(ColabError::Internal(format!(
            "job `{id}` is still \"{}\" but no executor is driving it; this route waits, it does not execute",
            record.state
        )));
    }
    Ok(Json(serde_json::to_value(record).unwrap_or(Value::Null)))
}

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

async fn serving_refusal() -> ColabResult<Json<Value>> {
    Err(ColabError::ServingRefused)
}

async fn fetch_runtime_resource(state: &ColabState, id: &str) -> ColabResult<Value> {
    let request = ColabRequest::get(runtime_path(id));
    google_call(state, &request, false).await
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
