use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::catalog::catalog;
use crate::config::{config_dir, database_path, snapshot_path, Config};
use crate::dialect::{AuthKind, Dialect};
use crate::error::{Error, Result};
use crate::ids::{AccountId, Millis, OAuthCredentialId};
use crate::model::{Account, ModelEntry, ModelSource, Provider};
use crate::oauth::reference::{
    parse_env_value, ReferenceConnection, ReferenceDb, ReferenceKey, ReferenceModel, ReferencePaths,
};
use crate::oauth::{platform as oauth_platform, AccountIdentity, TokenSet};
use crate::secret::{account_secret_id, Vault};
use crate::snapshot::RoutingSnapshot;
use crate::store::{OAuthCredentialRecord, Store};

pub const PROVIDER_MAP: &[(&str, &str)] = &[
    ("codex", "openai-codex"),
    ("agy", "antigravity"),
    ("antigravity", "antigravity"),
    ("github", "github-copilot"),
    ("github-copilot", "github-copilot"),
];

const REFUSED_WEB_SESSION: &[&str] = &[
    "claude-web",
    "deepseek-web",
    "gemini-web",
    "zai-web",
    "duckduckgo-web",
    "lmarena",
    "veoaifree-web",
];

const PROJECT_PLACEHOLDER: &str = "__REQUIRES_GCP_PROJECT__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferAction {
    Import,
    AlreadyPresent,
    NeedsRelogin,
    NeedsProject,
}

impl TransferAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::AlreadyPresent => "kept local",
            Self::NeedsRelogin => "needs a fresh login",
            Self::NeedsProject => "needs a Cloud Code project",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    OAuth(&'static str),
    ApiKey,
}

impl Credential {
    pub fn platform(self) -> Option<&'static str> {
        match self {
            Self::OAuth(platform) => Some(platform),
            Self::ApiKey => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OAuth(_) => "oauth",
            Self::ApiKey => "api-key",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlannedTransfer {
    pub reference_id: String,
    pub reference_provider: String,
    pub credential: Credential,
    pub provider_id: String,
    pub base_url: Option<String>,
    pub label: String,
    pub email: Option<String>,
    pub has_refresh: bool,
    pub fingerprint: Option<String>,
    pub was_active: bool,
    pub cloudcode_project: Option<String>,
    pub reason: Option<String>,
    pub action: TransferAction,
}

#[derive(Debug, Clone)]
pub struct MigrationPlan {
    pub source: PathBuf,
    pub source_hash: String,
    pub source_changed: bool,
    pub transfers: Vec<PlannedTransfer>,
    pub refused: Vec<(String, String)>,
    pub skipped: Vec<(String, String)>,
}

impl MigrationPlan {
    pub fn importable(&self) -> Vec<&PlannedTransfer> {
        self.transfers
            .iter()
            .filter(|t| {
                matches!(
                    t.action,
                    TransferAction::Import | TransferAction::NeedsProject
                )
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct AppliedTransfer {
    pub provider_id: String,
    pub account_id: String,
    pub label: String,
    pub provider_created: bool,
}

#[derive(Debug, Clone)]
pub struct MigrationReport {
    pub plan: MigrationPlan,
    pub applied: Vec<AppliedTransfer>,
    pub models_updated: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub config_path: PathBuf,
    pub snapshot_path: PathBuf,
}

impl fmt::Display for MigrationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} account(s) imported, {} failed",
            self.applied.len(),
            self.failed.len()
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct MigrationOptions {
    pub apply: bool,
    pub database: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub only: Vec<String>,
}

pub struct ReferenceCopy {
    _dir: tempfile::TempDir,
    path: PathBuf,
    original_hash: String,
    original: PathBuf,
}

impl fmt::Debug for ReferenceCopy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReferenceCopy")
            .field("path", &self.path)
            .field("original", &self.original)
            .finish_non_exhaustive()
    }
}

impl ReferenceCopy {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn original_hash(&self) -> &str {
        &self.original_hash
    }

    pub fn original_changed(&self) -> bool {
        match hash_file(&self.original) {
            Ok(current) => current != self.original_hash,
            Err(_) => false,
        }
    }
}

pub fn copy_reference_database(source: &Path) -> Result<ReferenceCopy> {
    if !source.exists() {
        return Err(Error::NotFound(format!(
            "no reference database at {}; pass --db with the correct path",
            source.display()
        )));
    }
    let original_hash = hash_file(source)?;
    let dir = tempfile::Builder::new()
        .prefix("mr-migrate-")
        .tempdir()
        .map_err(|e| Error::Store(format!("cannot create a temporary directory: {e}")))?;
    let target = dir.path().join("reference.sqlite");
    std::fs::copy(source, &target).map_err(|e| {
        Error::Store(format!(
            "cannot copy the reference database from {}: {e}",
            source.display()
        ))
    })?;
    for suffix in ["-wal", "-shm"] {
        let from = sibling(source, suffix);
        if from.exists() {
            let to = sibling(&target, suffix);
            std::fs::copy(&from, &to)
                .map_err(|e| Error::Store(format!("cannot copy {}: {e}", from.display())))?;
        }
    }
    {
        let connection = rusqlite::Connection::open(&target)
            .map_err(|e| Error::Store(format!("cannot open the copied reference database: {e}")))?;
        let _ = connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    Ok(ReferenceCopy {
        _dir: dir,
        path: target,
        original_hash,
        original: source.to_path_buf(),
    })
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(suffix);
    path.with_file_name(name)
}

pub fn hash_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|e| Error::Store(format!("cannot read {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| Error::Store(format!("cannot read {}: {e}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

pub fn reference_key(paths: &ReferencePaths) -> Result<Option<ReferenceKey>> {
    if !paths.env_file.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&paths.env_file).map_err(|e| {
        Error::InvalidState(format!(
            "cannot read the reference .env at {}: {e}",
            paths.env_file.display()
        ))
    })?;
    match parse_env_value(&text, "STORAGE_ENCRYPTION_KEY") {
        Some(secret) => Ok(Some(ReferenceKey::from_secret(&secret)?)),
        None => Ok(None),
    }
}

pub fn platform_for(reference_provider: &str) -> Option<&'static str> {
    let key = reference_provider.trim().to_ascii_lowercase();
    PROVIDER_MAP
        .iter()
        .find(|(from, _)| *from == key)
        .map(|(_, to)| *to)
        .filter(|to| oauth_platform(to).is_some())
}

pub fn previous_tokens_for(platform_id: &str, connection: &ReferenceConnection) -> TokenSet {
    let mut tokens = TokenSet::new(
        connection
            .access_token
            .as_ref()
            .map(|t| t.expose().to_owned())
            .unwrap_or_default(),
    );
    tokens.refresh_token = connection
        .refresh_token
        .as_ref()
        .map(|t| t.expose().to_owned());
    if let Some(expires) = connection.expires_at_ms {
        tokens.expires_at = Millis::from_millis(expires);
    }
    match platform_id {
        "openai-codex" => {
            if let Some(id_token) = connection.id_token.as_ref() {
                tokens.extra.insert(
                    "id_token".into(),
                    serde_json::Value::String(id_token.expose().to_owned()),
                );
            }
        }
        "github-copilot" => {
            tokens.refresh_token = connection
                .access_token
                .as_ref()
                .map(|t| t.expose().to_owned())
                .or(tokens.refresh_token);
        }
        "antigravity" => {
            if let Some(project) = cloudcode_project_from(connection) {
                tokens.extra.insert(
                    "cloudcode_project_id".into(),
                    serde_json::Value::String(project),
                );
            }
            tokens.extra.insert(
                "oauth_tier".into(),
                serde_json::Value::String("antigravity-ide".into()),
            );
        }
        _ => {}
    }
    tokens
}

pub fn cloudcode_project_from(connection: &ReferenceConnection) -> Option<String> {
    let value = connection.provider_data.get("projectId")?.as_str()?;
    if value == PROJECT_PLACEHOLDER || value.is_empty() || value.len() > 256 {
        return None;
    }
    let usable = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    usable.then(|| value.to_owned())
}

fn durable_credential<'a>(
    platform_id: &str,
    connection: &'a ReferenceConnection,
) -> Option<&'a str> {
    match platform_id {
        "github-copilot" => connection
            .access_token
            .as_ref()
            .or(connection.refresh_token.as_ref())
            .map(|t| t.expose()),
        _ => connection.refresh_token.as_ref().map(|t| t.expose()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyTarget {
    pub provider_id: String,
    pub base_url: Option<String>,
    pub label: Option<String>,
}

pub fn key_target(connection: &ReferenceConnection) -> Option<KeyTarget> {
    let provider = connection.provider.trim().to_ascii_lowercase();
    let node = provider.starts_with("openai-compatible") || provider.starts_with("custom-");
    if node {
        let base_url = connection
            .provider_data
            .get("baseUrl")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))?;
        let name = |key: &str| {
            connection
                .provider_data
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let label = name("nodeName").or_else(|| name("prefix"));
        if let Some(template) = catalog()
            .all()
            .iter()
            .find(|template| same_endpoint(&template.base_url, base_url))
        {
            return Some(KeyTarget {
                provider_id: template.id.clone(),
                base_url: None,
                label,
            });
        }
        let provider_id = sanitize_provider_id(
            &name("prefix")
                .or_else(|| label.clone())
                .unwrap_or_else(|| "openai-compatible".to_owned()),
        )?;
        return Some(KeyTarget {
            provider_id,
            base_url: Some(base_url.to_owned()),
            label,
        });
    }
    let provider_id = sanitize_provider_id(&provider)?;
    Some(KeyTarget {
        provider_id,
        base_url: None,
        label: None,
    })
}

fn same_endpoint(a: &str, b: &str) -> bool {
    fn normalise(url: &str) -> String {
        url.trim().trim_end_matches('/').to_ascii_lowercase()
    }
    !a.trim().is_empty() && normalise(a) == normalise(b)
}

fn sanitize_provider_id(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut dashed = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
            dashed = false;
        } else if !dashed && !out.is_empty() {
            out.push('-');
            dashed = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    (!out.is_empty() && out.len() <= 64).then_some(out)
}

pub fn plan_connection(
    connection: &ReferenceConnection,
    existing_identities: &BTreeMap<String, BTreeMap<String, String>>,
) -> PlanDecision {
    let provider_key = connection.provider.trim().to_ascii_lowercase();

    if REFUSED_WEB_SESSION.contains(&provider_key.as_str()) {
        return PlanDecision::Skip(
            "web-session authentication is never supported (project policy)".to_owned(),
        );
    }

    if !connection.auth_type.eq_ignore_ascii_case("oauth") {
        let Some(target) = key_target(connection) else {
            let reason = format!(
                "the reference calls this provider {} but records no endpoint for it, so there                  is no host to point a provider at",
                connection.provider
            );
            return PlanDecision::Skip(reason);
        };
        if connection
            .api_key
            .as_ref()
            .is_none_or(|key| key.expose().trim().is_empty())
        {
            return PlanDecision::Skip(
                "no API key is stored for this connection (the reference keeps a session cookie or an empty row here)"
                    .to_owned(),
            );
        }
        if target.base_url.is_none() && catalog().get(&target.provider_id).is_none() {
            return PlanDecision::Skip(format!(
                "this build ships no {} provider, so the key has nowhere to go; add the provider by hand first",
target.provider_id
            ));
        }
        return PlanDecision::Transfer(TransferAction::Import);
    }

    let Some(platform_id) = platform_for(&connection.provider) else {
        return PlanDecision::Skip(format!(
            "this build has no {} OAuth platform (not ported, or a different client identity)",
            connection.provider
        ));
    };

    if durable_credential(platform_id, connection).is_none() {
        return PlanDecision::Transfer(TransferAction::NeedsRelogin);
    }

    if platform_id == "antigravity" && cloudcode_project_from(connection).is_none() {
        return PlanDecision::Transfer(TransferAction::NeedsProject);
    }

    if platform_id == "github-copilot" {
        let token = durable_credential(platform_id, connection).unwrap_or_default();
        if !token.starts_with("gho_") {
            return PlanDecision::Transfer(TransferAction::NeedsRelogin);
        }
    }

    let identity = connection
        .email
        .clone()
        .unwrap_or_else(|| connection.id.clone());
    if existing_identities
        .get(platform_id)
        .is_some_and(|map| map.contains_key(&identity))
    {
        return PlanDecision::Transfer(TransferAction::AlreadyPresent);
    }

    PlanDecision::Transfer(TransferAction::Import)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDecision {
    Transfer(TransferAction),
    Skip(String),
}

fn blocker_reason(platform_id: &str, connection: &ReferenceConnection) -> Option<String> {
    match platform_id {
        "github-copilot"
            if durable_credential("github-copilot", connection)
                .is_some_and(|t| !t.starts_with("gho_")) =>
        {
            Some(
                "GitHub will not mint a Copilot session from this token (it is a GitHub App \
                 `ghu_` token, and the mint endpoint accepts approved clients only); log in again \
                 through the panel"
                    .to_owned(),
            )
        }
        "antigravity" if cloudcode_project_from(connection).is_none() => Some(
            "no Cloud Code project recorded; --apply will try to onboard one, and the account is \
             only created if that succeeds"
                .to_owned(),
        ),
        _ => None,
    }
}

pub fn plan_migration(
    database: &Path,
    db: &ReferenceDb,
    key: Option<&ReferenceKey>,
    existing: &Config,
    only: &[String],
) -> Result<MigrationPlan> {
    let connections = db.connections(key)?;
    let mut existing_identities: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for provider in &existing.providers {
        let AuthKind::OAuth { platform } = &provider.auth else {
            continue;
        };
        let entry = existing_identities.entry(platform.clone()).or_default();
        for account in &provider.accounts {
            if let Some(identity) = account.identity.as_deref() {
                entry.insert(identity.to_owned(), account.id.as_str().to_owned());
            }
            if let Some(label) = account.label.as_deref() {
                entry.insert(label.to_owned(), account.id.as_str().to_owned());
            }
        }
    }

    let filter: Vec<String> = only.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut transfers = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for connection in &connections {
        if !filter.is_empty() && !filter.contains(&connection.provider.to_ascii_lowercase()) {
            continue;
        }
        match plan_connection(connection, &existing_identities) {
            PlanDecision::Transfer(action) => {
                let credential = if connection.auth_type.eq_ignore_ascii_case("oauth") {
                    Credential::OAuth(platform_for(&connection.provider).expect(
                        "a Transfer decision for an OAuth connection implies a resolved platform",
                    ))
                } else {
                    Credential::ApiKey
                };
                let key = key_target(connection).filter(|_| credential == Credential::ApiKey);
                let provider_id = match (&credential, &key) {
                    (Credential::OAuth(platform), _) => (*platform).to_owned(),
                    (Credential::ApiKey, Some(target)) => target.provider_id.clone(),
                    (Credential::ApiKey, None) => {
                        unreachable!("a key transfer implies a resolved target")
                    }
                };
                let label = key
                    .as_ref()
                    .and_then(|target| target.label.clone())
                    .or_else(|| connection.email.clone())
                    .unwrap_or_else(|| format!("{}/{}", connection.provider, connection.id));
                transfers.push(PlannedTransfer {
                    reference_id: connection.id.clone(),
                    reference_provider: connection.provider.clone(),
                    credential,
                    provider_id,
                    base_url: key.and_then(|target| target.base_url),
                    label,
                    email: connection.email.clone(),
                    has_refresh: match credential {
                        Credential::OAuth(platform) => {
                            durable_credential(platform, connection).is_some()
                        }
                        Credential::ApiKey => connection.api_key.is_some(),
                    },
                    fingerprint: connection.credential_fingerprint(),
                    was_active: connection.is_active,
                    cloudcode_project: cloudcode_project_from(connection),
                    reason: credential
                        .platform()
                        .and_then(|platform| blocker_reason(platform, connection)),
                    action,
                });
            }
            PlanDecision::Skip(reason) => {
                if !skipped.iter().any(|(p, _)| p == &connection.provider) {
                    skipped.push((connection.provider.clone(), reason));
                }
            }
        }
    }

    let refused: Vec<(String, String)> = skipped
        .iter()
        .filter(|(p, _)| REFUSED_WEB_SESSION.contains(&p.as_str()))
        .map(|(p, r)| (p.clone(), r.clone()))
        .collect();
    let skipped: Vec<(String, String)> = skipped
        .into_iter()
        .filter(|(p, _)| !REFUSED_WEB_SESSION.contains(&p.as_str()))
        .collect();

    Ok(MigrationPlan {
        source: database.to_path_buf(),
        source_hash: String::new(),
        source_changed: false,
        transfers,
        refused,
        skipped,
    })
}

pub async fn run_migration(options: &MigrationOptions) -> Result<MigrationReport> {
    let paths = match &options.data_dir {
        Some(dir) => ReferencePaths {
            data_dir: dir.clone(),
            database: dir.join("storage.sqlite"),
            env_file: dir.join(".env"),
        },
        None => ReferencePaths::discover(),
    };
    let database = options
        .database
        .clone()
        .unwrap_or_else(|| paths.database.clone());
    let env_file = if database == paths.database {
        paths.env_file.clone()
    } else {
        database
            .parent()
            .map(|p| p.join(".env"))
            .unwrap_or_else(|| paths.env_file.clone())
    };
    let key = reference_key(&ReferencePaths {
        data_dir: paths.data_dir.clone(),
        database: database.clone(),
        env_file,
    })?;

    let copy = copy_reference_database(&database)?;
    let db = ReferenceDb::open_read_only(copy.path())?;
    if !db.has_provider_connections()? {
        return Err(Error::InvalidState(format!(
            "{} is not a reference database: it has no provider_connections table",
            database.display()
        )));
    }

    let mut config = Config::load_default()?;
    let mut plan = plan_migration(&database, &db, key.as_ref(), &config, &options.only)?;
    plan.source_hash = copy.original_hash().to_owned();
    plan.source_changed = copy.original_changed();
    drop(db);
    drop(copy);

    let config_path = crate::config::config_path();
    let snapshot_out = snapshot_path();
    if !options.apply {
        return Ok(MigrationReport {
            plan,
            applied: Vec::new(),
            models_updated: Vec::new(),
            failed: Vec::new(),
            config_path,
            snapshot_path: snapshot_out,
        });
    }

    let mut vault = Vault::open_default()?;
    let store = Store::open(&database_path())?;
    let mut applied = Vec::new();
    let mut models_updated = Vec::new();
    let mut failed = Vec::new();

    let copy = copy_reference_database(&database)?;
    let db = ReferenceDb::open_read_only(copy.path())?;
    let connections = db.connections(key.as_ref())?;
    let synced_models = db.synced_models()?;

    for transfer in plan.transfers.clone() {
        if !matches!(
            transfer.action,
            TransferAction::Import | TransferAction::NeedsProject | TransferAction::AlreadyPresent
        ) {
            continue;
        }
        let Some(connection) = connections.iter().find(|c| c.id == transfer.reference_id) else {
            failed.push((
                transfer.reference_id.clone(),
                "the connection disappeared from the reference between planning and import"
                    .to_owned(),
            ));
            continue;
        };
        let mut missing_models = false;
        if let Some(ids) = synced_models.get(&format!("{}:{}", connection.provider, connection.id))
        {
            missing_models = merge_provider_models(&mut config, &transfer.provider_id, ids);
        }

        if transfer.action == TransferAction::AlreadyPresent {
            if missing_models {
                models_updated.push(
                    transfer
                        .email
                        .clone()
                        .unwrap_or_else(|| transfer.label.clone()),
                );
            }
            continue;
        }

        match import_one(
            &mut config,
            &mut vault,
            &store,
            connection,
            &transfer,
            &synced_models,
            &mut applied,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => failed.push((transfer.reference_id.clone(), e.to_string())),
        }
    }

    if !applied.is_empty() || !models_updated.is_empty() {
        persist(&mut config, &config_path, &snapshot_out)?;
    }
    vault.flush()?;

    Ok(MigrationReport {
        plan,
        applied,
        models_updated,
        failed,
        config_path,
        snapshot_path: snapshot_out,
    })
}

#[allow(clippy::too_many_arguments)]
async fn import_one(
    config: &mut Config,
    vault: &mut Vault,
    store: &Store,
    connection: &ReferenceConnection,
    transfer: &PlannedTransfer,
    synced_models: &std::collections::HashMap<String, Vec<ReferenceModel>>,
    applied: &mut Vec<AppliedTransfer>,
) -> Result<()> {
    let Credential::OAuth(platform_id) = transfer.credential else {
        return import_api_key(config, vault, connection, transfer, synced_models, applied);
    };

    let platform = oauth_platform(platform_id).ok_or_else(|| {
        Error::InvalidState(format!(
            "the {platform_id} platform is not available in this build"
        ))
    })?;

    let previous = previous_tokens_for(platform_id, connection);
    let refresh_token = durable_credential(platform_id, connection)
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::InvalidState("no refreshable credential is present in the reference row".into())
        })?;

    let mut tokens = platform
        .refresh_with_context(&refresh_token, &previous)
        .await
        .map_err(|e| {
            Error::InvalidState(format!(
                "refresh failed, so nothing was imported for this account: {e}"
            ))
        })?;

    if platform_id == "antigravity"
        && tokens.extra.get("cloudcode_project_id").is_none()
        && transfer.cloudcode_project.is_none()
    {
        platform.complete_login(&mut tokens).await.map_err(|e| {
            Error::InvalidState(format!(
                "this Antigravity grant has no Cloud Code project and onboarding one failed \
                 ({e}); log in through the panel to attach a project"
            ))
        })?;
    }
    if platform_id == "antigravity" && tokens.extra.get("cloudcode_project_id").is_none() {
        if let Some(project) = transfer.cloudcode_project.as_deref() {
            tokens.extra.insert(
                "cloudcode_project_id".into(),
                serde_json::Value::String(project.to_owned()),
            );
        }
    }
    if platform_id == "antigravity" && tokens.extra.get("cloudcode_project_id").is_none() {
        return Err(Error::InvalidState(
            "no Cloud Code project is available for this Antigravity account; it would fail every \
             request, so nothing was imported"
                .into(),
        ));
    }

    let identity = match platform.account_identity(&tokens).await {
        Ok(identity) => identity,
        Err(_) => AccountIdentity {
            id: transfer.reference_id.clone(),
            label: transfer.label.clone(),
            email: transfer.email.clone(),
            plan: None,
        },
    };

    let provider_created = ensure_provider(config, transfer)?;

    let oauth_ref = OAuthCredentialId::generate();
    let vault_ref = format!(
        "provider/{}/oauth/{}",
        transfer.provider_id,
        oauth_ref.as_str()
    );

    let serialized = serde_json::to_string(&tokens)
        .map_err(|e| Error::InvalidState(format!("tokens could not be encoded: {e}")))?;
    vault.put(&vault_ref, &serialized)?;
    vault.flush()?;

    let mut record = OAuthCredentialRecord::new(platform_id, vault_ref.clone())
        .with_label(identity.label.clone())
        .with_scopes(tokens.scopes.clone());
    record.id = oauth_ref.clone();
    if tokens.expires_at.0 > 0 {
        record.expires_at = Some(tokens.expires_at);
    }
    if let Err(e) = store.put_oauth_credential(&record, Millis::now()) {
        return Err(Error::Store(format!(
            "the credential metadata could not be saved: {e}; the imported credential was kept \
             under the vault key {vault_ref} so it is not lost, but it has no account row — that \
             key cannot be re-imported automatically because the reference's token for it has \
             already been spent; attach it by hand or log in again"
        )));
    }

    let account_id = stable_account_id(&transfer.provider_id, &transfer.reference_id);

    if let Some(ids) = synced_models.get(&format!("{}:{}", connection.provider, connection.id)) {
        merge_provider_models(config, &transfer.provider_id, ids);
    }

    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == transfer.provider_id)
        .ok_or_else(|| Error::InvalidState("the provider vanished during import".into()))?;

    let mut replaced = false;
    for account in provider.accounts.iter_mut() {
        if account.id == account_id {
            account.oauth_ref = Some(oauth_ref.clone());
            account.label = Some(identity.label.clone());
            account.identity = identity.email.clone();
            account.enabled = transfer.was_active;
            replaced = true;
            break;
        }
    }
    if !replaced {
        provider.accounts.push(Account {
            id: account_id.clone(),
            label: Some(identity.label.clone()),
            identity: identity.email.clone(),
            owner: None,
            secret_ref: None,
            oauth_ref: Some(oauth_ref.clone()),
            priority: 0,
            weight: 0,
            enabled: transfer.was_active,
            max_concurrent: 0,
            models_allow: Vec::new(),
            models_deny: Vec::new(),
            model_plan: None,
            quota: Vec::new(),
            tags: Vec::new(),
            proxy: None,
            placeholders: Default::default(),
            credit_usd: None,
            billing_plan: None,
            model_billing: Default::default(),
            extra: Default::default(),
        });
    }

    applied.push(AppliedTransfer {
        provider_id: transfer.provider_id.clone(),
        account_id: account_id.as_str().to_owned(),
        label: identity.label.clone(),
        provider_created,
    });
    Ok(())
}

fn ensure_provider(config: &mut Config, transfer: &PlannedTransfer) -> Result<bool> {
    if config
        .providers
        .iter()
        .any(|p| p.id.as_str() == transfer.provider_id)
    {
        return Ok(false);
    }
    let provider = match (
        transfer.base_url.as_deref(),
        catalog().get(&transfer.provider_id),
    ) {
        (Some(base_url), _) => {
            let mut provider =
                Provider::new(transfer.provider_id.clone(), Dialect::OpenAi, base_url);
            provider.label = Some(transfer.label.clone());
            provider
        }
        (None, Some(template)) => template.to_provider(),
        (None, None) => {
            return Err(Error::NotFound(format!(
                "no catalogue entry for {}; add the provider by hand first",
                transfer.provider_id
            )))
        }
    };
    config.providers.push(provider);
    Ok(true)
}

fn import_api_key(
    config: &mut Config,
    vault: &mut Vault,
    connection: &ReferenceConnection,
    transfer: &PlannedTransfer,
    synced_models: &std::collections::HashMap<String, Vec<ReferenceModel>>,
    applied: &mut Vec<AppliedTransfer>,
) -> Result<()> {
    let key = connection
        .api_key
        .as_ref()
        .map(|secret| secret.expose())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            Error::InvalidState("no API key is stored for this connection in the reference".into())
        })?;

    let provider_created = ensure_provider(config, transfer)?;

    if let Some(ids) = synced_models.get(&format!("{}:{}", connection.provider, connection.id)) {
        merge_provider_models(config, &transfer.provider_id, ids);
    }

    let account_id = stable_account_id(&transfer.provider_id, &transfer.reference_id);
    let secret_id = account_secret_id(&transfer.provider_id, account_id.as_str());
    vault.put(&secret_id, key)?;
    vault.flush()?;

    let label = transfer.label.clone();
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == transfer.provider_id)
        .ok_or_else(|| Error::InvalidState("the provider vanished during import".into()))?;

    let mut replaced = false;
    for account in provider.accounts.iter_mut() {
        if account.id == account_id {
            account.secret_ref = Some(secret_id.clone());
            account.label = Some(label.clone());
            account.identity = transfer.email.clone();
            account.enabled = transfer.was_active;
            replaced = true;
            break;
        }
    }
    if !replaced {
        let mut account = Account::new(label.clone());
        account.id = account_id.clone();
        account.identity = transfer.email.clone();
        account.secret_ref = Some(secret_id);
        account.enabled = transfer.was_active;
        provider.accounts.push(account);
    }

    applied.push(AppliedTransfer {
        provider_id: transfer.provider_id.clone(),
        account_id: account_id.as_str().to_owned(),
        label,
        provider_created,
    });
    Ok(())
}

fn merge_provider_models(
    config: &mut Config,
    provider_id: &str,
    entries: &[ReferenceModel],
) -> bool {
    let Config {
        providers, aliases, ..
    } = config;
    let Some(provider) = providers.iter_mut().find(|p| p.id.as_str() == provider_id) else {
        return false;
    };
    merge_models(provider, entries, aliases)
}

fn merge_models(
    provider: &mut crate::model::Provider,
    entries: &[ReferenceModel],
    aliases: &mut Vec<crate::model::Alias>,
) -> bool {
    let mut changed = false;
    for entry in entries {
        if let Some(base) = entry.effort_variant_of(entries) {
            let target = base.to_owned();
            let before = provider.models.len();
            provider
                .models
                .retain(|m| !(m.id == entry.id && m.source == ModelSource::Manual));
            if provider.models.len() != before {
                changed = true;
            }
            for from in [entry.id.clone(), format!("{}/{}", provider.id, entry.id)] {
                if aliases.iter().any(|a| a.from.eq_ignore_ascii_case(&from)) {
                    continue;
                }
                aliases.push(crate::model::Alias {
                    from,
                    to: target.clone(),
                    generated: true,
                });
                changed = true;
            }
            continue;
        }
        match provider.models.iter_mut().find(|m| m.id == entry.id) {
            Some(existing) => {
                if existing.label.is_none() {
                    if let Some(label) = &entry.label {
                        existing.label = Some(label.clone());
                        changed = true;
                    }
                }
                if existing.max_output_tokens.is_none() {
                    if let Some(limit) = entry.output_token_limit {
                        existing.max_output_tokens = Some(limit);
                        changed = true;
                    }
                }
                if existing.context_length.is_none() {
                    if let Some(limit) = entry.input_token_limit {
                        existing.context_length = Some(limit);
                        changed = true;
                    }
                }
            }
            None => {
                provider.models.push(ModelEntry {
                    id: entry.id.clone(),
                    source: ModelSource::Manual,
                    label: entry.label.clone(),
                    context_length: entry.input_token_limit,
                    max_output_tokens: entry.output_token_limit,
                    capabilities: Vec::new(),
                    input_modalities: Vec::new(),
                    reasoning_levels: Vec::new(),
                    default_reasoning_level: None,
                    reasoning_wire: None,
                    input_price_per_mtok: None,
                    output_price_per_mtok: None,
                    pricing: None,
                    pricing_model: None,
                    request_overrides: None,
                    synced_at: None,
                    hidden: false,
                });
                changed = true;
            }
        }
    }
    changed
}

pub fn stable_account_id(provider_id: &str, reference_id: &str) -> AccountId {
    let mut hasher = Sha256::new();
    hasher.update(b"manarouter-migrate-omniroute-account-v1");
    hasher.update(provider_id.as_bytes());
    hasher.update([0]);
    hasher.update(reference_id.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    AccountId::from_raw(format!("mig-{hex}"))
}

fn persist(config: &mut Config, config_path: &Path, snapshot_out: &Path) -> Result<()> {
    let problems: Vec<String> = config
        .validate()
        .into_iter()
        .filter(|p| !p.contains("has no credential attached"))
        .collect();
    if !problems.is_empty() {
        return Err(Error::Config(format!(
            "the imported configuration is not valid, so nothing was written: {}",
            problems.join("; ")
        )));
    }
    let snapshot = RoutingSnapshot::compile(config)?;
    config.save(config_path)?;
    snapshot.write_to(snapshot_out)?;
    Ok(())
}

pub fn target_config_dir() -> PathBuf {
    config_dir()
}
