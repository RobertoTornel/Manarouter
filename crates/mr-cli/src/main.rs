//! `mr` — the Manarouter control CLI.
//!
//! One binary, thirteen subcommands, four exit codes beyond success. The shape of every flag is
//! documented in `docs/02-quickstart.md` and the exit-code contract below is part of `--help`;
//! both are held by tests in this file.
//!
//! Two invariants shape everything here:
//!
//! 1. **A credential is never printed in full** except the one-time plaintext of `key create`
//!    (see [`output`]). `config.json` holds only id references and hashes.
//! 2. **An invalid configuration never reaches disk.** Every mutation goes through [`Ctx::save`],
//!    which validates, compiles the routing snapshot in memory, and only then writes; a refusal
//!    leaves the previous files untouched and exits 3.

mod account;
mod alias;
mod combo;
mod config;
mod doctor;
mod doctor_live;
mod jobs;
mod key;
mod migrate;
mod models;
mod notebook;
mod output;
mod person;
mod provider;
mod raw;
mod serve;
mod vault;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use mr_core::config::Config;
use mr_core::snapshot::RoutingSnapshot;
use output::{say, warn, CliError, Exit};

/// Documented in `mr --help`; asserted by tests.
const EXIT_CODES: &str = "\
EXIT CODES
  0  success
  1  general failure (I/O, network, vault, a child process that died)
  2  usage error (unknown command or flag, missing argument, bad enum value, out-of-range index)
  3  validation failure (the change would put an invalid configuration on disk, or the existing
     configuration is already invalid)
  4  not found (provider, combo, account, client key or alias)
";

#[derive(Parser, Debug)]
#[command(
    name = "mr",
    version,
    about = "Manarouter control CLI: providers, accounts, combos, keys, migration, serve",
    after_help = EXIT_CODES,
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Operate on this configuration directory instead of the default. Also honoured when set as
    /// the MANAROUTER_CONFIG_DIR environment variable; the flag wins.
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// Print machine-readable JSON from read commands instead of tables.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Add, inspect, test, enable and remove providers.
    #[command(subcommand)]
    Provider(provider::ProviderCmd),
    /// Add, list, remove and re-prioritise accounts (credentials) on a provider.
    #[command(subcommand)]
    Account(account::AccountCmd),
    /// Named model routes: add, list, show, remove, and edit their steps.
    #[command(subcommand)]
    Combo(combo::ComboCmd),
    /// The people whose machines accounts egress through (a tag plus a proxy).
    #[command(subcommand)]
    Person(person::PersonCmd),
    /// List, add and remove alternative model spellings.
    #[command(subcommand)]
    Alias(alias::AliasCmd),
    /// Client keys the relay accepts from callers.
    #[command(subcommand)]
    Key(key::KeyCmd),
    /// Sync and list a provider's model catalogue.
    #[command(subcommand)]
    Models(models::ModelsCmd),
    /// Submit and drive custom GPU jobs (render, fine-tune, any container) on the job lane.
    #[command(subcommand)]
    Jobs(jobs::JobsCmd),
    /// Create a Jupyter notebook for Colab or Kaggle.
    #[command(subcommand)]
    Notebook(notebook::NotebookCmd),
    /// Send a fully custom HTTP request to one provider (any method, path, headers and body).
    #[command(subcommand)]
    Raw(raw::RawCmd),
    /// Inspect and rekey the encrypted secret vault.
    #[command(subcommand)]
    Vault(vault::VaultCmd),
    /// Show, validate and edit the configuration file.
    #[command(subcommand)]
    Config(config::ConfigCmd),
    /// Run the relay (data plane) and conductor (control plane) together.
    Serve(serve::ServeCmd),
    /// Import a previous OmniRoute installation (reads a copy, dry-run by default).
    Migrate(migrate::MigrateCmd),
    /// Check the installation: config, credentials, routing snapshot, ports.
    Doctor(DoctorCmd),
    /// Print version and configuration locations.
    Version,
}

/// `mr doctor`: the offline checks, and optionally one real request.
#[derive(Debug, clap::Args)]
pub struct DoctorCmd {
    /// Also send a real request, naming the model to call (for example
    /// `provider/model`). Creates a throwaway client key and removes it afterwards.
    ///
    /// Without a value the live half stops after authentication, which proves the key path and the
    /// running relay's snapshot without spending anything upstream. A named model sends one small
    /// chat completion, which may incur a provider charge.
    #[arg(long, value_name = "MODEL", num_args = 0..=1, default_missing_value = "")]
    pub live: Option<String>,
    /// The relay to probe, as a base URL (for example `http://127.0.0.1:21900`).
    ///
    /// Defaults to the relay address this configuration itself declares (`relay.host` and
    /// `relay.port`), so an installation moved off port 20900 needs no flag to check itself.
    /// The `MANAROUTER_RELAY_URL` environment variable wins over the configuration when set.
    #[arg(long, value_name = "URL")]
    pub relay_url: Option<String>,
}

/// Everything a subcommand needs from the invocation: the output mode. The configuration
/// directory resolves through mr-core (flag > `MANAROUTER_CONFIG_DIR` > platform default) and is
/// set before anything asks for a path.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub json: bool,
}

impl Ctx {
    /// The configuration directory in effect.
    pub fn config_dir(&self) -> PathBuf {
        mr_core::config::config_dir()
    }

    /// The configuration file path.
    pub fn config_path(&self) -> PathBuf {
        mr_core::config::config_path()
    }

    /// Load the configuration, defaulting to an empty one on first run.
    pub fn load(&self) -> Result<Config, CliError> {
        Config::load_default().map_err(CliError::from)
    }

    /// Open (and, if needed, create) the secret vault in the configuration directory.
    pub fn vault(&self) -> Result<mr_core::secret::Vault, CliError> {
        mr_core::secret::Vault::open_default().map_err(CliError::from)
    }

    /// Persist a changed configuration — the only write path in this CLI.
    ///
    /// Order matters and is tested: validate (advisory problems warn, real problems refuse with
    /// exit 3 and write nothing), compile the routing snapshot in memory (a snapshot that will not
    /// compile means the router could not serve this config, so nothing is written), save
    /// `config.json`, then write the snapshot. If the snapshot write fails after the config write,
    /// the error says exactly that, and `mr doctor` will report the mismatch.
    ///
    /// Printing is deliberately *not* done here: [`Ctx::finish`] merges this outcome into the
    /// command's own report so `--json` emits exactly one document.
    pub fn save(&self, cfg: &Config) -> Result<SaveOutcome, CliError> {
        let (problems, advisories) = partition_problems(cfg.validate());
        for a in &advisories {
            warn(a);
        }
        if !problems.is_empty() {
            return Err(CliError::validation(
                "the updated configuration is not valid; nothing was written",
            )
            .with_details(problems));
        }
        let snapshot = RoutingSnapshot::compile(cfg).map_err(|e| {
            CliError::validation(format!(
                "the updated configuration cannot be compiled into a routing snapshot; \
                 nothing was written: {e}"
            ))
        })?;
        let digest = snapshot.digest();

        let config_path = self.config_path();
        // `Config::save` writes a caller-chosen path; `save_default` targets config_path(), which
        // is the same directory --config-dir / MANAROUTER_CONFIG_DIR resolved above.
        cfg.save_default().map_err(CliError::from)?;

        let snapshot_path = mr_core::config::snapshot_path();
        snapshot.write_to(&snapshot_path).map_err(|e| {
            CliError::failure(format!(
                "configuration was written to {}, but the routing snapshot could not be updated \
                 at {}: {e}; run `mr doctor` to see the mismatch",
                config_path.display(),
                snapshot_path.display()
            ))
        })?;

        Ok(SaveOutcome {
            config: config_path,
            snapshot: snapshot_path,
            digest,
        })
    }

    /// Report a completed [`Ctx::save`] alongside a command's own result.
    ///
    /// `human` lines print first, then the two write confirmations. `extra_json` must be a JSON
    /// object; it is merged with `config`, `snapshot` and `digest` and printed as the single
    /// document `--json` readers get.
    pub fn finish(
        &self,
        out: &SaveOutcome,
        human: Vec<String>,
        extra_json: serde_json::Value,
    ) -> Result<(), CliError> {
        if self.json {
            let mut doc = extra_json;
            let obj = doc.as_object_mut().ok_or_else(|| {
                CliError::failure("internal: finish() extra_json must be an object")
            })?;
            obj.insert(
                "config".into(),
                serde_json::Value::String(out.config.display().to_string()),
            );
            obj.insert(
                "snapshot".into(),
                serde_json::Value::String(out.snapshot.display().to_string()),
            );
            obj.insert(
                "digest".into(),
                serde_json::Value::String(format!("{:#x}", out.digest)),
            );
            output::print_json(&doc)
        } else {
            for line in human {
                say(line);
            }
            say(format!("configuration written to {}", out.config.display()));
            say(format!(
                "routing snapshot written to {} (digest {:#x})",
                out.snapshot.display(),
                out.digest
            ));
            Ok(())
        }
    }
}

/// What a completed [`Ctx::save`] wrote, for [`Ctx::finish`].
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub config: PathBuf,
    pub snapshot: PathBuf,
    pub digest: u64,
}

/// Split `Config::validate`'s output into real problems (refuse) and advisories (warn).
///
/// Two advisory classes exist, both spelled by mr-core itself:
/// - a provider with no credential yet ("has no accounts") — the normal state between
///   `mr provider add` and `mr account add`, and refusing it would make the README's own
///   quickstart impossible;
/// - an account with no credential attached when the upstream may need none ("has no credential
///   attached") — mr-core's own comment on that one is "Not fatal".
///
/// Everything else — unknown providers, duplicate ids, unreachable aliases, a combo with no
/// enabled steps — is a reason not to write.
pub fn partition_problems(all: Vec<String>) -> (Vec<String>, Vec<String>) {
    // The classification lives in mr-core so the CLI, the panel's commit and the relay cannot
    // disagree about which problems are survivable.
    let (advisories, problems) = all
        .into_iter()
        .partition(|p| mr_core::config::is_advisory(p));
    (problems, advisories)
}

async fn dispatch(command: Command, ctx: &Ctx) -> Result<(), CliError> {
    match command {
        Command::Provider(c) => provider::run(c, ctx).await,
        Command::Account(c) => account::run(c, ctx).await,
        Command::Combo(c) => combo::run(c, ctx).await,
        Command::Person(c) => person::run(c, ctx).await,
        Command::Alias(c) => alias::run(c, ctx).await,
        Command::Key(c) => key::run(c, ctx).await,
        Command::Models(c) => models::run(c, ctx).await,
        Command::Jobs(c) => jobs::run(c, ctx).await,
        Command::Notebook(c) => notebook::run(c),
        Command::Raw(c) => raw::run(c, ctx).await,
        Command::Vault(c) => vault::run(c, ctx).await,
        Command::Config(c) => config::run(c, ctx).await,
        Command::Serve(c) => serve::run(c, ctx).await,
        Command::Migrate(c) => migrate::run(c, ctx).await,
        Command::Doctor(cmd) => doctor::run(ctx, cmd).await,
        Command::Version => version(ctx),
    }
}

/// `mr version`: identity plus where this invocation would read and write.
fn version(ctx: &Ctx) -> Result<(), CliError> {
    if ctx.json {
        output::print_json(&serde_json::json!({
            "name": "mr",
            "version": env!("CARGO_PKG_VERSION"),
            "config_dir": ctx.config_dir().display().to_string(),
            "config_path": ctx.config_path().display().to_string(),
        }))
    } else {
        say(format!("mr {}", env!("CARGO_PKG_VERSION")));
        say(format!("config dir: {}", ctx.config_dir().display()));
        say(format!("config file: {}", ctx.config_path().display()));
        Ok(())
    }
}

fn main() -> ExitCode {
    // `--config-dir` must reach the environment before anything resolves a path, so mr-core's
    // config_dir() sees it. Edition 2021: set_var is a plain, safe function here.
    let cli = Cli::parse();
    if let Some(dir) = &cli.config_dir {
        std::env::set_var("MANAROUTER_CONFIG_DIR", dir);
        // `Ctx::save` also writes the compiled routing snapshot, which mr-core keeps under its
        // *state* directory, and `--config-dir` does not move that one. Bound here to the same
        // directory, a second instance (or a test run) can no longer overwrite the default
        // installation's routes.snapshot with a snapshot compiled from its own configuration.
        // An explicit MANAROUTER_STATE_DIR still wins.
        if std::env::var_os("MANAROUTER_STATE_DIR").is_none() {
            std::env::set_var("MANAROUTER_STATE_DIR", dir);
        }
    }
    // Logging goes to stderr and never replaces a command's own output on stdout.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mr=info".into()),
        )
        .init();

    let ctx = Ctx { json: cli.json };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return ExitCode::from(Exit::Failure.code());
        }
    };
    match runtime.block_on(dispatch(cli.command, &ctx)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", e.render());
            ExitCode::from(e.exit.code())
        }
    }
}
