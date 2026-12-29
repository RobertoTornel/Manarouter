use clap::Subcommand;

use crate::output::CliError;
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    #[command(about = "Print the configuration file path.")]
    Path,
    #[command(about = "Check the configuration and report every problem (exit 3 if any).")]
    Validate,
    #[command(about = "Print the configuration (no secrets live in it; nothing is redacted away).")]
    Show,
    #[command(about = "Open config.json in $VISUAL/$EDITOR.")]
    Edit,
    #[command(about = "Change a listener port: mr config set-port relay 20900.")]
    SetPort {
        #[arg(help = "Which listener.")]
        target: PortTarget,
        #[arg(help = "New TCP port.")]
        port: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PortTarget {
    #[value(alias = "data", help = "The relay (data plane): relay in config.json.")]
    Relay,
    #[value(
        alias = "conductor",
        alias = "panel",
        help = "The conductor + panel (control plane): control in config.json."
    )]
    Control,
}

pub async fn run(cmd: ConfigCmd, ctx: &Ctx) -> Result<(), CliError> {
    let _ = (&cmd, ctx);
    Err(CliError::failure("`mr config` is not implemented yet"))
}
