//! # manarouter-conductor — the control plane
//!
//! Owns the config, the panel, combo authoring, OAuth and quota, and compiles the routing
//! snapshot the relay reads. It is never on the request path.
//!
//! Startup order matters and is mirrored by `state::AppState::new`:
//! load the configuration → resolve panel authentication → open the vault and compile the
//! initial snapshot → bind and serve → wait for a restart request, then exit cleanly so a
//! supervisor can bring us back.
//!
//! A configuration that will not parse or will not validate does **not** stop the process:
//! it starts degraded instead, serves the error in the panel, and lets the operator fix the
//! file in place. Refusing to start would leave no panel to fix it in.

use manarouter_conductor::auth::PanelAuth;
use manarouter_conductor::serve;
use manarouter_conductor::state::{AppState, ServeDirs, StateFiles};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "manarouter_conductor=info".into()),
        )
        .init();
    tracing::info!("manarouter-conductor {}", env!("CARGO_PKG_VERSION"));

    // Free functions, not methods: the paths derive from $XDG_CONFIG_HOME, not from the loaded
    // document, so they are read the same way `Config::load_default` reads them.
    let config_path = mr_core::config::config_path();
    let snapshot_path = mr_core::config::snapshot_path();
    let database_path = mr_core::config::database_path();
    let dirs = ServeDirs::discover();
    let files = || StateFiles {
        config_path: config_path.clone(),
        snapshot_path: snapshot_path.clone(),
        database_path: database_path.clone(),
        dirs: dirs.clone(),
    };

    // A one-run override of the panel port, used by `mr serve --control-port`.
    //
    // This binary parses no command-line arguments, so an environment variable is the channel a
    // parent process can use without a flag surface here that could drift from the panel's own
    // Settings view. It is read before anything binds, so a port change cannot arrive after the
    // listener exists.
    //
    // An unparseable value is an error rather than a silent fallback: silently binding the configured
    // port instead would make `mr serve --control-port 3000` appear to work while the panel listened
    // somewhere else.
    //
    // Resolved *before* the configuration is loaded, because the degraded path needs it too. A
    // second instance started against a broken config must not fall back to the default port and
    // collide with the one that is already listening — which is exactly what it did when this was
    // applied only on the healthy path: the override was read after the early return below, so a
    // degraded start ignored `--control-port` and tried to bind the default 20901.
    let port_override = match std::env::var_os("MANAROUTER_CONTROL_PORT") {
        Some(raw) => {
            let text = raw.to_string_lossy().to_string();
            Some(text.parse::<u16>().map_err(|_| {
                anyhow::anyhow!(
                    "MANAROUTER_CONTROL_PORT is not a valid port: {text:?} (expected 0-65535)"
                )
            })?)
        }
        None => None,
    };

    // A configuration that will not load is degraded, not fatal: the panel is the tool the
    // operator uses to fix it, so it has to come up even when the file is broken.
    let mut config = match mr_core::config::Config::load_default() {
        Ok(c) => c,
        Err(e) => {
            // The degraded config is the defaults, so the override has to be applied to *it* as
            // well; otherwise the panel binds the default port and a second instance cannot start.
            let mut fallback = mr_core::config::Config::default();
            if let Some(port) = port_override {
                fallback.control.port = port;
            }
            return degraded_serve(
                files(),
                format!("could not load the configuration: {e}"),
                fallback,
            )
            .await;
        }
    };

    if let Some(port) = port_override {
        tracing::info!(
            configured = config.control.port,
            override_port = port,
            "MANAROUTER_CONTROL_PORT overrides control.port for this run"
        );
        config.control.port = port;
    }

    // Authentication is resolved *before* anything is opened or bound: a panel that would be
    // exposed without a password must fail here, with the reason, rather than after the socket
    // is already listening. Refusing is degraded too — the error is shown in the panel rather
    // than killing it.
    let auth = match PanelAuth::resolve(
        &config.control.host,
        config.control.password_hash.clone(),
        config.control.allow_remote_without_password,
    ) {
        Ok(a) => a,
        Err(e) => {
            let msg = format!(
                "refusing to start the control plane: {e} — control.host is {} (a non-loopback \
                 address) and control.password_hash is not set. Set a panel password, or bind \
                 control.host to 127.0.0.1.",
                config.control.host
            );
            // The auth refusal happens after the load, so keep the resolved port override, but
            // force the degraded panel back onto loopback so an unauthenticated control plane is
            // never exposed on a non-loopback address.
            let mut degraded = config.clone();
            degraded.control.host = "127.0.0.1".to_owned();
            if let Some(port) = port_override {
                degraded.control.port = port;
            }
            return degraded_serve(files(), msg, degraded).await;
        }
    };

    let running_relay_port = config.relay.port;
    // Kept for the degraded fallback below: `AppState::new` takes ownership, but a failure there
    // still has to serve a panel, and that panel needs the resolved bind port.
    let bind_config = config.clone();

    let state = match AppState::new(config, files(), auth, running_relay_port, 0) {
        Ok(s) => s,
        Err(e) => {
            return degraded_serve(
                files(),
                format!("the control plane could not start: {e}"),
                bind_config,
            )
            .await;
        }
    };

    // A served kernel outlives this process: it is a container somebody else runs and bills for.
    // Reinstate what the journal remembers before serving, so a restart does not orphan a live
    // session that is still reachable and still costing money.
    state.kaggle.recover_serves().await;

    // Keep every in-flight serve run polled for the tunnel its kernel publishes. The request path
    // holds a client behind a down rental endpoint; without a poller on a timer, nothing notices
    // when that rental comes up, so the hold re-dials a dead URL until its budget runs out and
    // then fails over - the exact behaviour the hold exists to avoid.
    manarouter_conductor::lane_kaggle::spawn_serve_supervisor(state.clone());

    serve::serve(state.clone())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Only reachable through the restart endpoint's graceful shutdown: exit cleanly so a
    // supervisor (systemd `Restart=`, docker `--restart`, an init script) starts us again.
    tracing::info!("restart requested; exiting cleanly for the supervisor to restart the process");
    Ok(())
}

/// Build degraded state, serve it, and exit cleanly after a restart request.
///
/// `config` carries the bind address the degraded panel should use. It is the defaults plus any
/// `MANAROUTER_CONTROL_PORT` override, so a second instance started against a broken configuration
/// lands on the port it was asked for instead of colliding with the instance already listening on
/// the default one.
async fn degraded_serve(
    files: StateFiles,
    message: String,
    config: mr_core::config::Config,
) -> anyhow::Result<()> {
    tracing::error!(error = %message, "starting degraded: serving configuration error");
    let state = AppState::degraded(message, files, config);
    serve::serve(state)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    tracing::info!("restart requested; exiting cleanly for the supervisor to restart the process");
    Ok(())
}
