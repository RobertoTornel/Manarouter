use std::path::PathBuf;

use mr_core::oauth::migrate::{
    run_migration, Credential, MigrationOptions, MigrationReport, PlannedTransfer, TransferAction,
};

use crate::output::{say, warn, CliError};
use crate::Ctx;

#[derive(clap::Args, Debug)]
pub struct MigrateCmd {
    #[arg(value_enum, help = "Which system to import from.")]
    pub source: Source,
    #[arg(
        long,
        help = "Perform the import. Without it the command only reports what it would do."
    )]
    pub apply: bool,
    #[arg(
        long,
        value_name = "PATH",
        help = "Path to the reference database (default: ~/.omniroute/storage.sqlite)."
    )]
    pub db: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        help = "The reference data directory holding its `.env` (default: alongside the database)."
    )]
    pub data_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PROVIDER",
        help = "Only consider these reference providers (repeatable), for example `--only codex`."
    )]
    pub only: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Source {
    #[value(help = "Import an OmniRoute installation.")]
    Omniroute,
}

pub async fn run(cmd: MigrateCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd.source {
        Source::Omniroute => run_omniroute(cmd, ctx).await,
    }
}

async fn run_omniroute(cmd: MigrateCmd, ctx: &Ctx) -> Result<(), CliError> {
    let options = MigrationOptions {
        apply: cmd.apply,
        database: cmd.db.clone(),
        data_dir: cmd.data_dir.clone(),
        only: cmd.only.clone(),
    };
    let report = run_migration(&options)
        .await
        .map_err(|e| CliError::failure(e.to_string()))?;

    if ctx.json {
        return crate::output::print_json(&report_json(&report));
    }
    print_human(&report, cmd.apply);
    Ok(())
}

fn report_json(report: &MigrationReport) -> serde_json::Value {
    serde_json::json!({
        "source": report.plan.source.display().to_string(),
        "source_sha256": report.plan.source_hash,
        "source_changed_while_reading": report.plan.source_changed,
        "models_updated": report.models_updated,
        "transfers": report.plan.transfers.iter().map(transfer_json).collect::<Vec<_>>(),
        "refused": report.plan.refused.iter().map(|(p, r)| serde_json::json!({"provider": p, "reason": r})).collect::<Vec<_>>(),
        "skipped": report.plan.skipped.iter().map(|(p, r)| serde_json::json!({"provider": p, "reason": r})).collect::<Vec<_>>(),
        "applied": report.applied.iter().map(|a| serde_json::json!({
            "provider": a.provider_id,
            "account": a.account_id,
            "label": a.label,
            "provider_created": a.provider_created,
        })).collect::<Vec<_>>(),
        "failed": report.failed.iter().map(|(id, reason)| serde_json::json!({"connection": id, "reason": reason})).collect::<Vec<_>>(),
        "config": report.config_path.display().to_string(),
        "snapshot": report.snapshot_path.display().to_string(),
    })
}

fn transfer_json(t: &PlannedTransfer) -> serde_json::Value {
    serde_json::json!({
        "reference_id": t.reference_id,
        "reference_provider": t.reference_provider,
        "credential": t.credential.label(),
        "platform": t.credential.platform(),
        "provider": t.provider_id,
        "base_url": t.base_url,
        "label": t.label,
        "email": t.email,
        "has_refresh_token": t.has_refresh,
        "credential_fingerprint": t.fingerprint,
        "active_in_reference": t.was_active,
        "cloudcode_project": t.cloudcode_project,
        "reason": t.reason,
        "action": t.action.label(),
    })
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn print_human(report: &MigrationReport, applied: bool) {
    say(format!(
        "Reference database  {}",
        report.plan.source.display()
    ));
    say("                    (copy opened read-only; original untouched)");
    say(format!("Original sha256     {}", report.plan.source_hash));
    if report.plan.source_changed {
        warn(
            "the reference database changed while it was being read (it is probably running); \
             the import used the copy taken at the start",
        );
    }
    say(String::new());

    let importable = report.plan.importable();
    let keys = importable
        .iter()
        .filter(|t| t.credential == Credential::ApiKey)
        .count();
    let grants = importable.len() - keys;
    say(format!(
        "Credentials to import   {} ({} API key{}, {} OAuth grant{})",
        importable.len(),
        keys,
        plural(keys),
        grants,
        plural(grants)
    ));
    for transfer in &importable {
        let project = transfer
            .cloudcode_project
            .as_deref()
            .map(|p| format!("  project {p}"))
            .unwrap_or_default();
        let caveat = if transfer.action == TransferAction::NeedsProject {
            "  (needs Cloud Code onboarding)"
        } else {
            ""
        };
        let state = match transfer.credential {
            Credential::ApiKey => "key stored",
            Credential::OAuth(_) => "refreshable",
        };
        say(format!(
            "  {:<7} {} / {:<28} {}  {}{}{}",
            transfer.credential.label(),
            transfer.provider_id,
            transfer.email.as_deref().unwrap_or(&transfer.label),
            transfer
                .fingerprint
                .as_deref()
                .map(|f| format!("credential …{f}"))
                .unwrap_or_else(|| "credential present".to_owned()),
            state,
            project,
            caveat,
        ));
    }

    let untouched: Vec<&PlannedTransfer> = report
        .plan
        .transfers
        .iter()
        .filter(|t| t.action == TransferAction::AlreadyPresent)
        .collect();
    if !untouched.is_empty() {
        say(String::new());
        say(format!("Accounts already present   {}", untouched.len()));
        for transfer in untouched {
            say(format!(
                "  {} / {}   left alone",
                transfer.provider_id,
                transfer.email.as_deref().unwrap_or(&transfer.label)
            ));
        }
    }

    let relogin: Vec<&PlannedTransfer> = report
        .plan
        .transfers
        .iter()
        .filter(|t| t.action == TransferAction::NeedsRelogin)
        .collect();
    if !relogin.is_empty() {
        say(String::new());
        say(format!(
            "Accounts needing a fresh login   {}",
            relogin.len()
        ));
        for transfer in relogin {
            say(format!(
                "  {} / {}   {}",
                transfer.provider_id,
                transfer.email.as_deref().unwrap_or(&transfer.label),
                transfer
                    .reason
                    .as_deref()
                    .unwrap_or("the stored grant cannot be refreshed by this build")
            ));
        }
    }

    if !report.plan.refused.is_empty() {
        say(String::new());
        say(format!("Providers refused   {}", report.plan.refused.len()));
        for (provider, reason) in &report.plan.refused {
            say(format!("  {provider:<18} {reason}"));
        }
    }
    if !report.plan.skipped.is_empty() {
        say(String::new());
        say(format!("Providers skipped   {}", report.plan.skipped.len()));
        for (provider, reason) in &report.plan.skipped {
            say(format!("  {provider:<18} {reason}"));
        }
    }

    if !applied {
        say(String::new());
        say("Nothing was written. Re-run with --apply to perform the import.");
        return;
    }

    say(String::new());
    if report.applied.is_empty() && report.failed.is_empty() && report.models_updated.is_empty() {
        say("Nothing to import.");
        return;
    }
    if !report.models_updated.is_empty() {
        say(format!(
            "Model lists extended   {} (credential already present, models added)",
            report.models_updated.len()
        ));
        for label in &report.models_updated {
            say(format!("  {label}"));
        }
    }
    say(format!("Accounts imported   {}", report.applied.len()));
    for entry in &report.applied {
        say(format!(
            "  {} / {}   account {}{}",
            entry.provider_id,
            entry.label,
            entry.account_id,
            if entry.provider_created {
                "   (provider created)"
            } else {
                ""
            }
        ));
    }
    if !report.failed.is_empty() {
        warn(format!(
            "{} account(s) could not be imported:",
            report.failed.len()
        ));
        for (connection, reason) in &report.failed {
            say(format!("  {connection}   {reason}"));
        }
    }
    if !report.applied.is_empty() {
        say(String::new());
        say(format!(
            "configuration written to {}",
            report.config_path.display()
        ));
        say(format!(
            "routing snapshot written to {}",
            report.snapshot_path.display()
        ));
        say(
            "Keys were copied into the vault and grants were refreshed. No upstream was called to \
             prove them, so a key the reference stored but never used will fail on first use. The \
             relay picks the new accounts up on its next snapshot reload.",
        );
    }
}
