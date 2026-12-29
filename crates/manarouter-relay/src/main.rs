use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "manarouter-relay",
    version,
    about = "The data plane: accepts OpenAI- and Anthropic-shaped requests and routes them.",
    long_about = None
)]
struct Args {
    #[arg(long, help = "Interface to bind. Overrides the configuration file.")]
    host: Option<String>,

    #[arg(long, help = "TCP port. Overrides the configuration file.")]
    port: Option<u16>,

    #[arg(
        long,
        help = "Configuration directory. Defaults to ~/.config/manarouter."
    )]
    config_dir: Option<std::path::PathBuf>,

    #[arg(long, help = "Log filter, in tracing-subscriber syntax.")]
    log: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if let Some(dir) = &args.config_dir {
        std::env::set_var("MANAROUTER_CONFIG_DIR", dir);
    }

    init_tracing(args.log.as_deref());

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        config_dir = %mr_core::config::config_dir().display(),
        "manarouter-relay starting"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("could not start the async runtime: {e}"))?;

    let outcome = runtime.block_on(async move {
        manarouter_relay::startup::serve(manarouter_relay::startup::RelayOptions {
            host: args.host.clone(),
            port: args.port,
        })
        .await
    });

    match outcome {
        Ok(()) => Ok(()),
        Err(e) => {
            eprintln!("manarouter-relay: {e}");
            std::process::exit(2);
        }
    }
}

fn init_tracing(flag: Option<&str>) {
    use tracing_subscriber::EnvFilter;

    let filter = std::env::var("RUST_LOG")
        .ok()
        .or_else(|| flag.map(str::to_owned))
        .unwrap_or_else(|| "manarouter_relay=info".to_owned());

    let filter = EnvFilter::try_new(&filter).unwrap_or_else(|e| {
        eprintln!("manarouter-relay: ignoring an unparseable log filter ({e})");
        EnvFilter::new("manarouter_relay=info")
    });

    tracing_subscriber::fmt().with_env_filter(filter).init();
}
