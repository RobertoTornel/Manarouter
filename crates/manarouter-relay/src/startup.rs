use std::net::SocketAddr;
use std::sync::Arc;

use crate::select::Health;
use crate::server::{self, AppState};
use crate::state::RelayState;
use mr_core::config::Config;
use mr_core::secret::Vault;

#[derive(Debug, Default, Clone)]
pub struct RelayOptions {
    pub host: Option<String>,
    pub port: Option<u16>,
}

#[derive(Debug)]
pub struct StartupError(pub String);

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartupError {}

impl StartupError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

pub fn resolve_addr(options: &RelayOptions, config: &Config) -> Result<SocketAddr, StartupError> {
    let host = options
        .host
        .clone()
        .unwrap_or_else(|| config.relay.host.clone());
    let port = options.port.unwrap_or(config.relay.port);

    let rendered = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    rendered.parse().map_err(|e| {
        StartupError::new(format!(
            "could not interpret \"{host}\" and port {port} as an address: {e}"
        ))
    })
}

pub fn keyless_bind_is_allowed(
    addr: SocketAddr,
    keys_configured: bool,
    no_key_required: bool,
    allow_remote_without_key: bool,
) -> bool {
    if no_key_required {
        addr.ip().is_loopback() || allow_remote_without_key
    } else {
        keys_configured || addr.ip().is_loopback()
    }
}

pub fn load_config() -> Result<Config, StartupError> {
    let config = Config::load_default().map_err(|e| {
        StartupError::new(format!(
            "could not read the configuration: {e}\nlooked in {}",
            mr_core::config::config_path().display()
        ))
    })?;

    let mut problems = Vec::new();
    for problem in config.validate() {
        if mr_core::config::is_advisory(&problem) {
            tracing::warn!(%problem, "configuration advisory");
        } else {
            problems.push(problem);
        }
    }
    if !problems.is_empty() {
        let mut message = String::from("the configuration is not valid:");
        for problem in &problems {
            message.push_str("\n  - ");
            message.push_str(problem);
        }
        return Err(StartupError::new(message));
    }
    Ok(config)
}

fn build_state(config: &Config, addr: SocketAddr) -> Result<AppState, StartupError> {
    let relay = Arc::new(
        RelayState::from_disk_snapshot(config)
            .map_err(|e| StartupError::new(format!("could not load the routing table: {e}")))?
            .with_bind_addr(addr),
    );

    let keys_configured = relay.keys_are_configured();
    if !keyless_bind_is_allowed(
        addr,
        keys_configured,
        config.no_key_required,
        config.allow_remote_without_key,
    ) {
        return Err(StartupError::new(format!(
            "refusing to bind {addr} without client keys: loopback is permitted by default; for remote access set \
             no_key_required and allow_remote_without_key"
        )));
    }
    if !keys_configured || config.no_key_required {
        tracing::warn!(
            bind = %addr,
            no_key_required = config.no_key_required,
            "relay permits requests without client keys"
        );
    }
    tracing::info!(
        keys = relay.key_count(),
        combos = relay.table().snapshot.combos().len(),
        providers = relay.table().snapshot.providers().len(),
        "routing table loaded"
    );

    let vault = Arc::new(
        Vault::open_default()
            .map_err(|e| StartupError::new(format!("could not open the credential vault: {e}")))?,
    );

    let refresh_vault = Vault::open(mr_core::config::config_dir()).map_err(|e| {
        StartupError::new(format!(
            "could not reopen the credential vault for token refresh: {e}"
        ))
    })?;
    let refresh_store = Arc::new(mr_core::oauth::refresh::VaultStore::new(refresh_vault));
    let oauth_refreshers = oauth_refreshers_over(refresh_store);
    let oauth_store = Arc::new(
        mr_core::store::Store::open(&mr_core::config::database_path())
            .map_err(|e| StartupError::new(format!("could not open OAuth metadata store: {e}")))?,
    );

    let reload_handle = Arc::clone(&relay);

    let kv_usage = Arc::new(crate::kv_budget::AdmissionPool::new());

    let batch_executor = crate::server::ServerBatchExecutor::default();
    let batch = crate::batch::BatchLane::open(
        mr_core::config::state_dir().join("batches"),
        Arc::clone(&kv_usage),
        Arc::new(batch_executor.clone()),
        0,
    );

    let jobs = Arc::new(crate::jobs::JobLane::open(
        mr_core::config::state_dir().join("jobs"),
    ));
    let orphaned = jobs.reap_orphans();
    if orphaned > 0 {
        tracing::warn!(orphaned, "marked interrupted jobs failed after the restart");
    }

    let waker_dir = mr_core::config::config_dir();

    let control_token = mr_core::control_auth::provision_token()
        .map_err(|e| StartupError::new(format!("could not provision the control token: {e}")))?;

    let state = AppState {
        relay,
        store: Arc::clone(&oauth_store),
        no_key_required: config.no_key_required,
        health: Arc::new(Health::new()),
        vault,
        oauth_refreshers: Arc::new(oauth_refreshers),
        quota: Arc::new(crate::quota::QuotaManager::new(oauth_store)),
        sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
        activity: Arc::new(crate::activity::ActivityLog::new()),
        account_inflight: Arc::new(crate::state::AccountInflight::default()),
        kv_usage,
        batch,
        jobs,
        auto_start_rentals: config.auto_start_rentals,
        waker: Arc::new(crate::modal_wake::ModalWaker::new(waker_dir)),
        kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        rental_cooldown: config.rental_cooldown.clone(),
        control_token: Arc::from(control_token),
    };
    if config.auto_start_rentals {
        tracing::info!(
            "auto-start rentals enabled: a down modal-vllm endpoint triggers a modal deploy of              its staged bundle and holds the request through the boot; the flag is a startup              posture, so turning it off requires a restart"
        );
    }

    batch_executor.install(state.clone());
    state.batch.start_workers(crate::batch::workers_from_env());

    spawn_config_reloader(reload_handle);

    Ok(state)
}

fn oauth_refreshers_over(
    refresh_store: Arc<mr_core::oauth::refresh::VaultStore>,
) -> std::collections::HashMap<String, Arc<mr_core::oauth::refresh::Refresher>> {
    mr_core::oauth::platforms()
        .iter()
        .map(|platform| {
            (
                platform.id().to_owned(),
                Arc::new(mr_core::oauth::refresh::Refresher::new(
                    *platform,
                    refresh_store.clone(),
                )),
            )
        })
        .collect()
}

type Prepared = (AppState, SocketAddr, Option<tokio_rustls::TlsAcceptor>);

fn prepare(options: &RelayOptions) -> Result<Prepared, StartupError> {
    let config = load_config()?;
    let addr = resolve_addr(options, &config)?;
    let tls = config
        .relay
        .tls
        .as_ref()
        .map(super::server::tls_acceptor)
        .transpose()
        .map_err(|e| StartupError::new(format!("could not configure relay TLS: {e}")))?;
    Ok((build_state(&config, addr)?, addr, tls))
}

async fn recover(options: &RelayOptions, mut error: StartupError) -> Option<Prepared> {
    use axum::{
        routing::{any, get},
        Router,
    };
    use std::time::Duration;

    let port = options
        .port
        .or_else(|| {
            let bytes = std::fs::read(mr_core::config::config_path()).ok()?;
            let config: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            u16::try_from(config["relay"]["port"].as_u64()?).ok()
        })
        .unwrap_or(mr_core::DEFAULT_RELAY_PORT);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tracing::error!(%error, %addr, "relay startup failed, retrying in recovery mode");

    let (status, current) = tokio::sync::watch::channel(error.0.clone());
    let app = Router::new()
        .route("/healthz", get(server::healthz))
        .route("/api/hello", any(server::healthz))
        .fallback(
            move |headers: axum::http::HeaderMap, uri: axum::http::Uri| {
                let current = current.clone();
                async move { server::recovery_response(&headers, &uri, &current.borrow()) }
            },
        );
    let listen = async {
        let result = match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => axum::serve(listener, app).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(%error, %addr, "recovery endpoint unavailable");
        }
        std::future::pending::<std::convert::Infallible>().await
    };
    tokio::pin!(listen);
    let mut shutdown = std::pin::pin!(server::shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => return None,
            never = &mut listen => match never {},
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                match prepare(options) {
                    Ok(ready) => return Some(ready),
                    Err(next) if next.0 != error.0 => {
                        tracing::error!(error = %next, "relay still recovering");
                        status.send_replace(next.0.clone());
                        error = next;
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

pub async fn serve(options: RelayOptions) -> Result<(), StartupError> {
    let (state, addr, tls) = match prepare(&options) {
        Ok(ready) => ready,
        Err(error) => match recover(&options, error).await {
            Some(ready) => ready,
            None => return Ok(()),
        },
    };
    mr_core::quota::antigravity::spawn_version_refresher();
    server::serve(state, addr, tls)
        .await
        .map_err(|e| StartupError::new(format!("the listener failed: {e}")))
}

fn spawn_config_reloader(relay: Arc<RelayState>) {
    tokio::spawn(async move {
        let path = mr_core::config::config_path();
        let mut last_seen = config_fingerprint(&path);
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let now = config_fingerprint(&path);
            if now == last_seen {
                continue;
            }
            last_seen = now;
            match relay.reload() {
                Ok(digest) => tracing::info!(
                    digest,
                    providers = relay.table().snapshot.providers().len(),
                    "routing table reloaded from an external configuration change"
                ),
                Err(e) => tracing::warn!(
                    error = %e,
                    "a configuration change was detected but could not be applied; keeping the \
                     current routing table"
                ),
            }
        }
    });
}

fn config_fingerprint(path: &std::path::Path) -> Option<mr_core::file_signature::FileSignature> {
    mr_core::file_signature::FileSignature::read(path)
}
