//! Build the relay from local configuration and recover from startup errors.

use std::net::SocketAddr;
use std::sync::Arc;

use crate::select::Health;
use crate::server::{self, AppState};
use crate::state::RelayState;
use mr_core::config::Config;
use mr_core::secret::Vault;

/// What the relay needs before it can serve.
///
/// `host`/`port` are `Option` rather than defaulted so "not passed" stays distinguishable from
/// "passed the default": a value with a default cannot tell those apart and would silently override a
/// configuration file that says something else.
#[derive(Debug, Default, Clone)]
pub struct RelayOptions {
    /// Interface to bind, overriding the configuration file.
    pub host: Option<String>,
    /// TCP port, overriding the configuration file.
    pub port: Option<u16>,
}

/// Why a relay could not start.
///
/// A plain message rather than an error type: every one of these is terminal, printed for a human, and
/// nothing downstream branches on which it was.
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

/// Resolve the bind address from the options, then the configuration, then the default.
///
/// Precedence is the flag, then the configuration file, then the struct default. The flag has to win
/// or the option is a lie; the file has to beat the default or the setting is a decoration.
pub fn resolve_addr(options: &RelayOptions, config: &Config) -> Result<SocketAddr, StartupError> {
    let host = options
        .host
        .clone()
        .unwrap_or_else(|| config.relay.host.clone());
    let port = options.port.unwrap_or(config.relay.port);

    // An IPv6 literal contains colons, so `{host}:{port}` is ambiguous and does not parse:
    // `::1:20900` is read as a malformed address rather than as port 20900 on `::1`. Bracketing is
    // how a socket address disambiguates, and an operator typing `--host ::1` should not have to know
    // that — the error message would send them looking for a networking problem instead of a syntax
    // one.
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

/// Whether a relay without client keys may bind this address.
///
/// A deliberate keyless mode is still only remote-accessible when the separate remote override is
/// enabled. The helper stays pure so startup policy can be tested without binding a socket.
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

/// Load and validate the configuration, reporting every problem rather than the first.
///
/// A missing file is the normal first run and `Config::load_default` already treats it as such;
/// anything else is a real problem for the operator to fix, and it is returned rather than panicked
/// because release builds set `panic = "abort"`.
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

    // Missing keys are permitted only by the explicit config flag (or the bootstrap case where
    // no keys exist at all), and remotely only when the separate escape hatch is also explicit.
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

    // The reloader needs its own handle, taken before `relay` is moved into the state.
    let reload_handle = Arc::clone(&relay);

    let kv_usage = Arc::new(crate::kv_budget::AdmissionPool::new());

    // The batch lane is built before the state and given no workers yet, because it needs the state
    // (to resolve a model and dispatch an item) and the state needs the lane (to serve `/v1/batches`).
    // Opening it first also recovers unfinished batches from disk here, synchronously, before the
    // listener exists: a batch that was interrupted by the last restart is queued by the time the
    // first client can ask about it, instead of appearing to hang until the next restart.
    //
    // The executor is a handle rather than a value so that it can be filled in afterwards; the lane
    // holds it as a `dyn ItemExecutor` and never knows the difference.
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
    // Driver tasks died with the previous process: any non-terminal record on disk is now work
    // nothing advances. Marking them failed is honest; their logs still explain how far they got.
    let orphaned = jobs.reap_orphans();
    if orphaned > 0 {
        tracing::warn!(orphaned, "marked interrupted jobs failed after the restart");
    }

    // The config directory the waker stages from — the same free function RelayState
    // captured at build, so the waker reads the tree the conductor stages into.
    let waker_dir = mr_core::config::config_dir();

    // Shared internal authentication for the loopback `/control` endpoints. Provisioned before
    // the listener exists so the conductor can read it at call time; an existing valid token is
    // reused across relay restarts.
    let control_token = mr_core::control_auth::provision_token()
        .map_err(|e| StartupError::new(format!("could not provision the control token: {e}")))?;

    let state = AppState {
        relay,
        quota_store: Arc::clone(&oauth_store),
        no_key_required: config.no_key_required,
        health: Arc::new(Health::new()),
        vault,
        oauth_refreshers: Arc::new(oauth_refreshers),
        quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&oauth_store))),
        oauth_store,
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

    // Now that the state exists, hand the executor the pieces it needs and let the workers drain
    // whatever was recovered. Until this point the queue is populated and nothing consumes it, which
    // is exactly the state a recovered-but-not-yet-started batch should be in.
    batch_executor.install(state.clone());
    state.batch.start_workers(crate::batch::workers_from_env());

    // Adopt routing changes written by the control plane, without a restart.
    //
    // The control plane compiles the snapshot and writes `config.json`, but the relay holds its own
    // copy in memory from startup. Until this existed, every import or model addition required
    // stopping and starting the relay — and the failure was quiet: `/v1/models` listed the old set and
    // a request for a new model was a 404 that looked like a typo.
    //
    // A polling task rather than an inotify watcher: the file is small, this is off the request path,
    // and a poll cannot miss an event that an editor's rename dance would confuse. One `stat` per
    // interval is cheaper than the machinery that would replace it.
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
    let mut config = load_config()?;
    if let Some(port) = std::env::var("MANAROUTER_CONTROL_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
    {
        config.control.port = port;
    }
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

/// During recovery, keep a loopback error endpoint and retry the complete startup path.
/// A successful retry opens the real vault, store and workers before it serves inference.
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

/// Re-read the configuration periodically and install a freshly compiled snapshot when it changed.
///
/// Failures are logged and the loop continues: a configuration that momentarily will not parse (a
/// half-written file, a hand-edit in progress) must not take down a relay that is serving traffic. The
/// previously installed snapshot keeps working, which is the whole point of keeping routing data in an
/// atomically swappable handle.
fn spawn_config_reloader(relay: Arc<RelayState>) {
    tokio::spawn(async move {
        let path = mr_core::config::config_path();
        let mut last_seen = config_fingerprint(&path);
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
        // The first tick fires immediately; the initial state was just loaded, so skip it.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let now = config_fingerprint(&path);
            if now == last_seen {
                continue;
            }
            // Record before attempting the reload: a file that will not compile must not be retried on
            // every tick forever, and once it *does* compile the mtime changes again.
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
