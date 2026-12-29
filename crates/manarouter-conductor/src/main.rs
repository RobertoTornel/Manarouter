use manarouter_conductor::auth::PanelAuth;
use manarouter_conductor::serve;
use manarouter_conductor::state::{AppState, ServeDirs, StateFiles};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("manarouter-conductor {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "manarouter_conductor=info".into()),
        )
        .init();
    tracing::info!("manarouter-conductor {}", env!("CARGO_PKG_VERSION"));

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

    let port_override = port_override_env("MANAROUTER_CONTROL_PORT")?;
    let relay_override = port_override_env("MANAROUTER_RELAY_PORT")?;

    let mut config = match mr_core::config::Config::load_default() {
        Ok(c) => c,
        Err(e) => {
            let mut fallback = mr_core::config::Config::default();
            fallback.control.port = port_override.unwrap_or(fallback.control.port);
            fallback.relay.port = relay_override.unwrap_or(fallback.relay.port);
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
            let mut degraded = config.clone();
            degraded.control.host = "127.0.0.1".to_owned();
            degraded.relay.port = relay_override.unwrap_or(degraded.relay.port);
            return degraded_serve(files(), msg, degraded).await;
        }
    };

    let running_relay_port = relay_override.unwrap_or(config.relay.port);
    let mut bind_config = config.clone();
    bind_config.relay.port = running_relay_port;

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

    state.kaggle.recover_serves().await;
    manarouter_conductor::lane_kaggle::spawn_serve_supervisor(state.clone());

    serve::serve(state)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    tracing::info!("restart requested; exiting cleanly for the supervisor to restart the process");
    Ok(())
}

fn port_override_env(name: &str) -> anyhow::Result<Option<u16>> {
    std::env::var_os(name)
        .map(|raw| {
            let text = raw.to_string_lossy();
            text.parse::<u16>().map_err(|_| {
                anyhow::anyhow!("{name} is not a valid port: {text:?} (expected 0–65535)")
            })
        })
        .transpose()
}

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
