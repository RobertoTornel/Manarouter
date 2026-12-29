use clap::Subcommand;

use crate::output::CliError;
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum VaultCmd {
    #[command(about = "List stored secret ids with fingerprints. Values are never printed.")]
    List,
    #[command(about = "Decrypt everything, re-encrypt with a new random key, and rotate vault.key.")]
    Rekey,
}

pub async fn run(cmd: VaultCmd, ctx: &Ctx) -> Result<(), CliError> {
    let _ = (&cmd, ctx);
    Err(CliError::failure("`mr vault` is not implemented yet"))
}
