use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use mr_core::config::Config;
use mr_core::file_signature::FileSignature;
use mr_core::secret::Vault;
use mr_core::snapshot::{RoutingSnapshot, SnapshotHandle};
use tokio::sync::{Mutex, Notify, RwLock};

use crate::auth::PanelAuth;

#[derive(Debug, Clone, Default)]
pub struct ServeDirs {
    pub panel: Option<PathBuf>,
    pub docs: Option<PathBuf>,
}

impl ServeDirs {
    pub fn discover() -> Self {
        let mut bases: Vec<PathBuf> = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            bases.push(cwd.clone());
            let mut up = cwd;
            for _ in 0..2 {
                match up.parent() {
                    Some(p) => {
                        up = p.to_path_buf();
                        bases.push(up.clone());
                    }
                    None => break,
                }
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut up = exe.parent().map(Path::to_path_buf);
            for _ in 0..5 {
                match up {
                    Some(p) => {
                        up = p.parent().map(Path::to_path_buf);
                        bases.push(p);
                    }
                    None => break,
                }
            }
        }
        let panel = bases
            .iter()
            .map(|b| b.join("panel"))
            .find(|p| p.join("index.html").is_file());
        let docs = bases.iter().map(|b| b.join("docs")).find(|p| p.is_dir());
        Self { panel, docs }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<Config>>,
    pub config_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub vault: Arc<Mutex<Vault>>,
    pub oauth_sessions: mr_core::oauth::session::OAuthSessions,
    pub mutation_lock: Arc<Mutex<()>>,
    pub store: Arc<mr_core::store::Store>,
    pub auth: Arc<RwLock<PanelAuth>>,
    pub snapshot: SnapshotHandle,
    pub restart: RestartSignal,
    pub running_ports: Arc<RunningPorts>,
    pub dirs: ServeDirs,
    pub started_at: Instant,
    pub config_seen: Arc<StdMutex<Option<FileSignature>>>,
    pub kaggle: crate::lane_kaggle::KaggleState,
    pub startup_error: Arc<StdMutex<Option<String>>>,
}

#[derive(Debug, Default)]
pub struct RunningPorts {
    pub relay: AtomicU16,
    pub control: AtomicU16,
}

#[derive(Debug)]
pub enum CommitError {
    Validation(Vec<String>),
    Save(String),
}

impl CommitError {
    pub fn details(&self) -> Vec<serde_json::Value> {
        match self {
            Self::Validation(problems) => problems
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
            other => vec![serde_json::Value::from(other.message())],
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Validation(_) => "the configuration is not valid".to_string(),
            Self::Save(m) => format!("could not save the configuration: {m}"),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    pub warnings: Vec<String>,
}

#[derive(Debug, Default)]
pub struct VaultTx {
    writes: Vec<(String, Option<String>)>,
}

#[derive(Clone, Default)]
pub struct RestartSignal {
    notify: Arc<Notify>,
    pending: Arc<AtomicBool>,
}

impl RestartSignal {
    pub fn request(&self) {
        self.pending.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    pub async fn wait(&self) {
        self.notify.notified().await;
    }
}

#[derive(Debug, Clone)]
pub struct StateFiles {
    pub config_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub database_path: PathBuf,
    pub dirs: ServeDirs,
}

impl AppState {
    pub fn new(
        config: Config,
        files: StateFiles,
        auth: PanelAuth,
        running_relay_port: u16,
        running_control_port: u16,
    ) -> Result<Self, String> {
        let StateFiles {
            config_path,
            snapshot_path,
            database_path,
            dirs,
        } = files;
        let dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| format!("{} has no parent directory", config_path.display()))?
            .to_path_buf();
        let vault = Vault::open(&dir)
            .map_err(|e| format!("cannot open the vault in {}: {e}", dir.display()))?;
        let snapshot = compile_initial(&config, &snapshot_path)?;
        let store = mr_core::store::Store::open(&database_path)
            .map_err(|e| format!("cannot open {}: {e}", database_path.display()))?;
        let state = Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
            snapshot_path,
            vault: Arc::new(Mutex::new(vault)),
            oauth_sessions: mr_core::oauth::session::OAuthSessions::new(),
            mutation_lock: Arc::new(Mutex::new(())),
            store: Arc::new(store),
            auth: Arc::new(RwLock::new(auth)),
            snapshot: SnapshotHandle::new(snapshot),
            restart: RestartSignal::default(),
            running_ports: Arc::new(RunningPorts {
                relay: AtomicU16::new(running_relay_port),
                control: AtomicU16::new(running_control_port),
            }),
            dirs,
            started_at: Instant::now(),
            config_seen: Arc::new(StdMutex::new(None)),
            kaggle: crate::lane_kaggle::KaggleState::with_journal(),
            startup_error: Arc::new(StdMutex::new(None)),
        };
        state.mark_config_seen();
        Ok(state)
    }

    pub fn degraded(message: impl Into<String>, files: StateFiles, config: Config) -> Self {
        let StateFiles {
            config_path,
            snapshot_path,
            database_path,
            dirs,
        } = files;
        let dir = config_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let vault = Vault::open(&dir).unwrap_or_else(|_| Vault::in_memory());
        let store = mr_core::store::Store::open(&database_path).unwrap_or_else(|_| {
            mr_core::store::Store::open_in_memory()
                .expect("an ephemeral store can always be opened")
        });
        let auth = PanelAuth::resolve(
            &config.control.host,
            config.control.password_hash.clone(),
            config.control.allow_remote_without_password,
        )
        .unwrap_or_else(|_| {
            PanelAuth::resolve("127.0.0.1", config.control.password_hash.clone(), false)
                .expect("loopback panel never refuses")
        });
        Self {
            config: Arc::new(RwLock::new(config.clone())),
            config_path,
            snapshot_path,
            vault: Arc::new(Mutex::new(vault)),
            oauth_sessions: mr_core::oauth::session::OAuthSessions::new(),
            mutation_lock: Arc::new(Mutex::new(())),
            store: Arc::new(store),
            auth: Arc::new(RwLock::new(auth)),
            snapshot: SnapshotHandle::new(RoutingSnapshot::default()),
            restart: RestartSignal::default(),
            running_ports: Arc::new(RunningPorts {
                relay: AtomicU16::new(config.relay.port),
                control: AtomicU16::new(config.control.port),
            }),
            dirs,
            started_at: Instant::now(),
            config_seen: Arc::new(StdMutex::new(None)),
            kaggle: crate::lane_kaggle::KaggleState::with_journal(),
            startup_error: Arc::new(StdMutex::new(Some(message.into()))),
        }
    }

    pub fn startup_error(&self) -> Option<String> {
        self.startup_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn clear_startup_error(&self) {
        *self.startup_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub async fn current_config(&self) -> Config {
        self.config.read().await.clone()
    }

    pub async fn reload_from_disk(&self) -> bool {
        if !self.config_file_changed() {
            return false;
        }
        let _guard = self.mutation_lock.lock().await;
        if !self.config_file_changed() {
            return false;
        }

        let seen = self.config_fingerprint();
        let on_disk = match Config::load(&self.config_path) {
            Ok(config) => config,
            Err(_) if !self.config_path.exists() => {
                tracing::debug!(path = %self.config_path.display(), "no configuration file to reload");
                return false;
            }
            Err(e) => {
                tracing::warn!(
                    path = %self.config_path.display(),
                    error = %e,
                    "configuration could not be re-read; keeping the running copy"
                );
                return false;
            }
        };
        *self
            .config_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = seen;

        let was_degraded = self.startup_error().is_some();
        if *self.config.read().await == on_disk && !was_degraded {
            return false;
        }

        let snapshot = match RoutingSnapshot::compile(&on_disk) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                tracing::warn!(
                    path = %self.config_path.display(),
                    error = %e,
                    "the configuration on disk would not compile; keeping the running copy"
                );
                return false;
            }
        };

        self.snapshot.install(snapshot);
        if let Err(e) = self.sync_auth_from_config(&on_disk).await {
            tracing::warn!(error = %e, "reloaded auth configuration is invalid; keeping active auth policy");
        }
        *self.config.write().await = on_disk;
        if was_degraded {
            self.clear_startup_error();
            tracing::info!("the configuration on disk is valid again; clearing the degraded state");
        }
        tracing::info!("configuration reloaded from disk");
        true
    }

    fn config_fingerprint(&self) -> Option<FileSignature> {
        FileSignature::read(&self.config_path)
    }

    fn config_file_changed(&self) -> bool {
        let Some(now) = self.config_fingerprint() else {
            return false;
        };
        let seen = self
            .config_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *seen != Some(now)
    }

    fn mark_config_seen(&self) {
        let Some(now) = self.config_fingerprint() else {
            return;
        };
        let mut seen = self
            .config_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *seen = Some(now);
    }

    pub fn running_control_port(&self) -> u16 {
        let bound = self.running_ports.control.load(Ordering::SeqCst);
        if bound != 0 {
            return bound;
        }
        self.config
            .try_read()
            .map(|c| c.control.port)
            .unwrap_or_default()
    }

    pub fn running_relay_port(&self) -> u16 {
        self.running_ports.relay.load(Ordering::SeqCst)
    }

    pub async fn commit_locked(&self, next: Config) -> Result<CommitOutcome, CommitError> {
        let current = self.config.read().await.clone();
        self.commit_locked_with(next, move |cfg| {
            let tolerated: HashSet<String> = current.validate().into_iter().collect();
            cfg.validate()
                .into_iter()
                .filter(|problem| !tolerated.contains(problem))
                .collect()
        })
        .await
    }

    pub async fn commit_locked_with<F>(
        &self,
        next: Config,
        validate: F,
    ) -> Result<CommitOutcome, CommitError>
    where
        F: FnOnce(&Config) -> Vec<String>,
    {
        let problems = validate(&next);
        let (advisories, fatal): (Vec<String>, Vec<String>) = problems
            .into_iter()
            .partition(|problem| mr_core::config::is_advisory(problem));
        for advisory in &advisories {
            tracing::warn!(problem = %advisory, "configuration advisory");
        }
        if !fatal.is_empty() {
            return Err(CommitError::Validation(fatal));
        }

        let snapshot = RoutingSnapshot::compile(&next).map_err(|e| {
            CommitError::Validation(vec![format!("the routing snapshot would not compile: {e}")])
        })?;

        next.save(&self.config_path).map_err(|e| {
            tracing::error!(
                error = %e,
                path = %self.config_path.display(),
                "could not save the configuration"
            );
            CommitError::Save(format!("could not save the configuration: {e}"))
        })?;

        if let Err(e) = snapshot.write_to(&self.snapshot_path) {
            tracing::error!(
                error = %e,
                path = %self.snapshot_path.display(),
                "the routing snapshot could not be written; the configuration was saved and the \
                 previous snapshot keeps serving until the next successful commit"
            );
        }
        self.snapshot.install(snapshot);
        *self.config.write().await = next;
        self.mark_config_seen();
        Ok(CommitOutcome {
            warnings: advisories,
        })
    }

    pub async fn tx_put(&self, tx: &mut VaultTx, id: &str, value: &str) -> Result<(), String> {
        let mut vault = self.vault.lock().await;
        let previous = vault.get(id).map_err(|e| e.to_string())?;
        vault.put_and_flush(id, value).map_err(|e| e.to_string())?;
        tx.writes.push((id.to_owned(), previous));
        Ok(())
    }

    pub async fn tx_copy_secret(
        &self,
        tx: &mut VaultTx,
        old_id: &str,
        new_id: &str,
    ) -> Result<bool, String> {
        let existing = {
            let vault = self.vault.lock().await;
            vault.get(old_id).map_err(|e| e.to_string())?
        };
        let Some(secret) = existing else {
            return Ok(false);
        };
        self.tx_put(tx, new_id, &secret).await?;
        Ok(true)
    }

    pub async fn tx_rollback(&self, tx: VaultTx) {
        if tx.writes.is_empty() {
            return;
        }
        let mut vault = self.vault.lock().await;
        for (id, previous) in tx.writes.iter().rev() {
            let outcome = match previous {
                Some(value) => vault.put(id, value),
                None => {
                    vault.delete(id);
                    Ok(())
                }
            };
            if let Err(e) = outcome {
                tracing::warn!(secret_id = %id, error = %e, "could not roll back a vault write");
            }
        }
        if let Err(e) = vault.flush() {
            tracing::warn!(error = %e, "could not flush the vault after a rollback");
        }
    }

    pub async fn delete_secret(&self, id: &str) {
        let mut vault = self.vault.lock().await;
        if vault.delete(id) {
            if let Err(e) = vault.flush() {
                tracing::warn!(secret_id = %id, error = %e, "could not flush the vault after a delete");
            }
        }
    }

    pub async fn delete_secrets_with_prefix(&self, prefix: &str) -> usize {
        let mut vault = self.vault.lock().await;
        let ids: Vec<String> = vault
            .ids()
            .into_iter()
            .filter(|id| id.starts_with(prefix))
            .collect();
        let mut removed = 0;
        for id in &ids {
            if vault.delete(id) {
                removed += 1;
            }
        }
        if removed > 0 {
            if let Err(e) = vault.flush() {
                tracing::warn!(error = %e, "could not flush the vault after a cascade delete");
            }
        }
        removed
    }

    pub async fn replace_password_hash(
        &self,
        hash: Option<String>,
        bind_host: &str,
        allow_remote_without_password: bool,
    ) -> Result<(), String> {
        let next = PanelAuth::resolve(bind_host, hash, allow_remote_without_password)
            .map_err(|e| e.to_string())?;
        *self.auth.write().await = next;
        Ok(())
    }

    pub async fn sync_auth_from_config(&self, config: &Config) -> Result<(), String> {
        let changed = {
            let current = self.auth.read().await;
            current.bind_host != config.control.host
                || current.password_hash != config.control.password_hash
                || current.allow_remote_without_password
                    != config.control.allow_remote_without_password
        };
        if changed {
            self.replace_password_hash(
                config.control.password_hash.clone(),
                &config.control.host,
                config.control.allow_remote_without_password,
            )
            .await?;
        }
        Ok(())
    }
}

pub fn compile_initial(config: &Config, path: &Path) -> Result<RoutingSnapshot, String> {
    let snapshot = RoutingSnapshot::compile(config)
        .map_err(|e| format!("the routing snapshot will not compile: {e}"))?;
    if let Err(e) = snapshot.write_to(path) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "could not persist the initial snapshot; it will be rewritten on the next save"
        );
    }
    Ok(snapshot)
}
