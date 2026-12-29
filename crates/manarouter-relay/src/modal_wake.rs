use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEPLOY_CAP: Duration = Duration::from_secs(600);

pub const MIN_DEPLOY_INTERVAL: Duration = Duration::from_secs(30);

pub const RETRY_BACKOFF_START: Duration = Duration::from_secs(5);
pub const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(15);

pub const BUNDLE_FILENAME: &str = "modal_app.py";
pub const STAGING_ROOT: &str = "gpu-deploys";

pub fn split_credential(credential: &str) -> Option<(String, String)> {
    let mut parts = credential.split('.');
    let id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return None;
    }
    if id.trim().is_empty() || secret.trim().is_empty() {
        return None;
    }
    if credential.chars().any(char::is_whitespace) {
        return None;
    }
    Some((id.to_owned(), secret.to_owned()))
}

pub fn bundle_dir(config_dir: &Path, provider_id: &str, account_id: &str) -> PathBuf {
    config_dir
        .join(STAGING_ROOT)
        .join(provider_id)
        .join(account_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeOutcome {
    Waking,
    RecentDeploy,
    NoBundle,
    NoCredential,
}

impl WakeOutcome {
    pub fn holds(self) -> bool {
        matches!(self, WakeOutcome::Waking | WakeOutcome::RecentDeploy)
    }
}

type DeployRunner = dyn Fn(PathBuf, String, String) -> Result<(), String> + Send + Sync;
type Pairs = Arc<Mutex<HashMap<(String, String), Arc<PairState>>>>;

#[derive(Default)]
struct PairState {
    in_flight: AtomicUsize,
    last_deploy: Mutex<Option<Instant>>,
    missing_logged: Mutex<bool>,
    credential_logged: Mutex<bool>,
}

#[derive(Clone)]
pub struct ModalWaker {
    config_dir: PathBuf,
    pairs: Pairs,
    runner: Arc<DeployRunner>,
}

impl ModalWaker {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self::with_runner(config_dir, run_deploy)
    }

    pub fn with_runner<F>(config_dir: impl Into<PathBuf>, runner: F) -> Self
    where
        F: Fn(PathBuf, String, String) -> Result<(), String> + Send + Sync + 'static,
    {
        Self {
            config_dir: config_dir.into(),
            pairs: Arc::new(Mutex::new(HashMap::new())),
            runner: Arc::new(runner),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn in_flight(&self, provider_id: &str, account_id: &str) -> usize {
        let pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs
            .get(&(provider_id.to_owned(), account_id.to_owned()))
            .map(|pair| pair.in_flight.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn last_deploy(&self, provider_id: &str, account_id: &str) -> Option<Instant> {
        let pairs = Arc::clone(&self.pairs);
        let guard = pairs.lock().unwrap_or_else(|e| e.into_inner());
        let pair = guard.get(&(provider_id.to_owned(), account_id.to_owned()))?;
        let lock = pair.last_deploy.lock().unwrap_or_else(|e| e.into_inner());
        *lock
    }

    pub async fn wake(
        &self,
        provider_id: &str,
        account_id: &str,
        credential: Option<&str>,
    ) -> WakeOutcome {
        let pair = self.pair_state(provider_id, account_id);
        let dir = bundle_dir(&self.config_dir, provider_id, account_id);

        if !dir.join(BUNDLE_FILENAME).exists() {
            let mut logged = pair
                .missing_logged
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*logged {
                *logged = true;
                tracing::warn!(
                    provider = %provider_id,
                    account = %account_id,
                    bundle = %dir.display(),
                    "auto-start is on but no deployment bundle is staged; the request will park                      and fail over as before. Stage one with a deployment from the panel, or set                      auto_start_rentals false"
                );
            }
            return WakeOutcome::NoBundle;
        }

        let Some((token_id, token_secret)) = credential.and_then(split_credential) else {
            let mut logged = pair
                .credential_logged
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*logged {
                *logged = true;
                tracing::warn!(
                    provider = %provider_id,
                    account = %account_id,
                    "auto-start is on but the account's credential is not a usable Modal token                      pair; the request will park and fail over as before"
                );
            }
            return WakeOutcome::NoCredential;
        };

        let is_starter = pair
            .in_flight
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if !is_starter {
            return WakeOutcome::Waking;
        }
        {
            let mut last = pair.last_deploy.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(since) = *last {
                if since.elapsed() < MIN_DEPLOY_INTERVAL {
                    pair.in_flight.store(0, Ordering::SeqCst);
                    return WakeOutcome::RecentDeploy;
                }
            }
            *last = Some(Instant::now());
        }

        let provider_owned = provider_id.to_owned();
        let account_owned = account_id.to_owned();
        let runner = Arc::clone(&self.runner);
        let pair = Arc::clone(&pair);
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                runner(dir.clone(), token_id, token_secret)
            })
            .await;
            match result {
                Ok(Ok(())) => tracing::info!(
                    provider = %provider_owned,
                    account = %account_owned,
                    "auto-start: the deployment finished"
                ),
                Ok(Err(e)) => tracing::warn!(
                    provider = %provider_owned,
                    account = %account_owned,
                    error = %e,
                    "auto-start: the deployment failed; the held requests keep polling their own budget"
                ),
                Err(e) => tracing::warn!(
                    provider = %provider_owned,
                    account = %account_owned,
                    error = %e,
                    "auto-start: the deployment task was dropped"
                ),
            }
            pair.in_flight.store(0, Ordering::SeqCst);
        });
        WakeOutcome::Waking
    }

    fn pair_state(&self, provider_id: &str, account_id: &str) -> Arc<PairState> {
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs
            .entry((provider_id.to_owned(), account_id.to_owned()))
            .or_insert_with(|| Arc::new(PairState::default()))
            .clone()
    }
}

fn run_deploy(dir: PathBuf, token_id: String, token_secret: String) -> Result<(), String> {
    let log_path = dir.join("modal-deploy.last.log");
    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("could not open the deploy log {}: {e}", log_path.display()))?;
    let stderr = stdout.try_clone().map_err(|e| {
        format!(
            "could not open a second handle on the deploy log {}: {e}",
            log_path.display()
        )
    })?;
    let mut child = std::process::Command::new("modal")
        .args(["deploy", "modal_app.py"])
        .current_dir(&dir)
        .env("MODAL_TOKEN_ID", &token_id)
        .env("MODAL_TOKEN_SECRET", &token_secret)
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("could not start the modal CLI: {e}"))?;
    let deadline = Instant::now() + DEPLOY_CAP;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "the deployment exited with {status}; the tail is in {}",
                    log_path.display()
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "the deployment did not finish within {:?} and was killed",
                        DEPLOY_CAP
                    ));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(format!("could not watch the deployment: {e}")),
        }
    }
}
