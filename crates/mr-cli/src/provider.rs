use bytes::Bytes;
use clap::Subcommand;
use http::Method;
use mr_core::catalog::{catalog, load_error};
use mr_core::dialect::{AuthKind, Capability, Dialect, KeyStrategy};
use mr_core::ids::ProviderId;
use mr_core::model::{CooldownScope, Provider};
use mr_core::secret::provider_secret_id;

use crate::output::{
    all_labels, paint, parse_choice, redact_text, require_provider, require_provider_mut, say,
    serde_label, CliError, Table,
};
use crate::Ctx;

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum ProviderCmd {
    #[command(about = "Add a provider: a catalogue id, or a dialect + base URL for a custom endpoint.")]
    Add(AddArgs),
    #[command(about = "List configured providers.")]
    List,
    #[command(about = "Show one provider in full.")]
    Show {
        #[arg(help = "Provider id.")]
        id: String,
    },
    #[command(about = "Remove a provider and clean up combo steps, aliases, routing defaults, and vault entries.")]
    Remove {
        #[arg(help = "Provider id.")]
        id: String,
        #[arg(long, help = "Accepted for compatibility; references are cleaned up automatically.")]
        force: bool,
    },
    #[command(about = "Rename a provider id and update all combos, aliases, routing defaults, keys, and credentials.")]
    Rename {
        #[arg(help = "Current provider id.")]
        old_id: String,
        #[arg(help = "New provider id.")]
        new_id: String,
    },
    #[command(about = "Re-enable a disabled provider.")]
    Enable {
        #[arg(help = "Provider id.")]
        id: String,
    },
    #[command(about = "Disable a provider without deleting it.")]
    Disable {
        #[arg(help = "Provider id.")]
        id: String,
    },
    #[command(about = "Define or replace a named model plan for this provider.")]
    Plan {
        #[arg(help = "Provider id.")]
        id: String,
        #[arg(help = "Plan name, e.g. free, pro, edu.")]
        plan: String,
        #[arg(
            long = "allow",
            value_name = "MODEL",
            help = "Model ids and single-trailing-* patterns the plan allows; repeat for more than one."
        )]
        models: Vec<String>,
        #[arg(long, help = "Remove the plan entirely (every account on it becomes un-gated).")]
        clear: bool,
        #[arg(long, help = "Human label for the panel.")]
        label: Option<String>,
    },
    #[command(about = "List a provider's model plans.")]
    Plans {
        #[arg(help = "Provider id.")]
        id: String,
    },
    #[command(about = "Make one real, minimal authenticated request and report the upstream's actual response.")]
    Test {
        #[arg(help = "Provider id.")]
        id: String,
        #[arg(
            long,
            help = "Model to exercise (default: the provider's first model, or a catalogue probe)."
        )]
        model: Option<String>,
    },
}

#[derive(clap::Args, Debug)]
pub struct AddArgs {
    #[arg(help = "Catalogue id (openai), dialect spelling, or new provider id for a custom endpoint.")]
    pub target: String,
    #[arg(long, help = "Name for the new provider (defaults to the catalogue id, or to target).")]
    pub id: Option<String>,
    #[arg(long, value_name = "DIALECT", help = "Wire dialect for a custom endpoint (open-ai, anthropic, google, ...).")]
    pub dialect: Option<String>,
    #[arg(long, value_name = "URL", help = "Base URL of a custom endpoint.")]
    pub base_url: Option<String>,
    #[arg(long, help = "Human label shown in tables and the panel.")]
    pub label: Option<String>,
    #[arg(long = "from-catalog", value_name = "ID", help = "Seed from this catalogue template instead of the positional.")]
    pub from_catalog: Option<String>,
    #[arg(
        long,
        value_name = "KIND",
        help = "How the credential is attached: bearer, api-key, header:NAME[:PREFIX], query[:PARAM], oauth:PLATFORM."
    )]
    pub auth: Option<String>,
    #[arg(
        long = "capability",
        value_name = "CAPABILITY",
        help = "Add a capability (--capability chat, --capability audio-transcription, ...)."
    )]
    pub capability: Vec<String>,
    #[arg(
        long = "header",
        value_name = "NAME: VALUE",
        help = "Add a static header (--header \"anthropic-version: 2023-06-01\")."
    )]
    pub header: Vec<String>,
    #[arg(long = "key-strategy", value_name = "STRATEGY", help = "Account selection strategy for this provider.")]
    pub key_strategy: Option<String>,
    #[arg(
        long = "cooldown-scope",
        value_name = "SCOPE",
        help = "What a refusal takes out of rotation: account (default), model, or provider."
    )]
    pub cooldown_scope: Option<String>,
    #[arg(long = "connect-timeout-ms", value_name = "MS", help = "TCP connect timeout in milliseconds.")]
    pub connect_timeout_ms: Option<u64>,
    #[arg(long = "ttfb-timeout-ms", value_name = "MS", help = "Time-to-first-byte timeout in milliseconds.")]
    pub ttfb_timeout_ms: Option<u64>,
    #[arg(long = "idle-timeout-ms", value_name = "MS", help = "Idle-connection timeout in milliseconds.")]
    pub idle_timeout_ms: Option<u64>,
    #[arg(long = "total-timeout-ms", value_name = "MS", help = "Whole-request timeout in milliseconds (0 = unlimited).")]
    pub total_timeout_ms: Option<u64>,
}

pub(crate) fn capability_choices() -> Vec<String> {
    Capability::ALL.iter().map(serde_label).collect()
}

pub async fn run(cmd: ProviderCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        ProviderCmd::Add(a) => add(ctx, a),
        ProviderCmd::Plan {
            id,
            plan,
            models,
            clear,
            label,
        } => set_plan(ctx, &id, &plan, models, clear, label),
        ProviderCmd::Plans { id } => plans(ctx, &id),
        ProviderCmd::List => list(ctx),
        ProviderCmd::Show { id } => show(ctx, &id),
        ProviderCmd::Remove { id, force } => remove(ctx, &id, force),
        ProviderCmd::Rename { old_id, new_id } => rename(ctx, &old_id, &new_id),
        ProviderCmd::Enable { id } => set_enabled(ctx, &id, true),
        ProviderCmd::Disable { id } => set_enabled(ctx, &id, false),
        ProviderCmd::Test { id, model } => test(ctx, &id, model.as_deref()).await,
    }
}

fn check_id(id: &str) -> Result<(), CliError> {
    if id.is_empty() {
        return Err(CliError::usage("a provider id cannot be empty"));
    }
    if id.len() > 64 {
        return Err(CliError::usage(format!(
            "provider id `{id}` is longer than 64 characters"
        )));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(CliError::usage(format!(
            "provider id `{id}` may only contain letters, digits, `-`, `_` and `.`"
        )));
    }
    Ok(())
}

pub(crate) fn parse_auth(raw: &str) -> Result<AuthKind, CliError> {
    let trimmed = raw.trim();
    let lowered = trimmed.to_ascii_lowercase();
    if let Ok(kind) = serde_json::from_str::<AuthKind>(&format!("\"{lowered}\"")) {
        return Ok(kind);
    }
    let (head, rest) = match trimmed.split_once(':') {
        Some((h, r)) => (h.trim().to_ascii_lowercase(), Some(r.trim().to_owned())),
        None => (lowered, None),
    };
    match head.as_str() {
        "bearer" => Ok(AuthKind::Bearer),
        "api-key" | "api-key-header" | "apikey" => Ok(AuthKind::ApiKeyHeader {
            header: rest.unwrap_or_else(|| "x-api-key".to_owned()),
        }),
        "header" => {
            let spec = rest.ok_or_else(|| {
                CliError::usage(
                    "--auth header expects `header:NAME[:PREFIX]`, e.g. `header:x-api-key`",
                )
            })?;
            let (name, prefix) = match spec.split_once(':') {
                Some((n, p)) => (n.trim().to_owned(), p.trim().to_owned()),
                None => (spec.trim().to_owned(), String::new()),
            };
            if name.is_empty() {
                return Err(CliError::usage(format!(
                    "invalid --auth `{raw}`: header name is empty"
                )));
            }
            Ok(AuthKind::Header { name, prefix })
        }
        "query" | "query-param" => Ok(AuthKind::QueryParam {
            param: rest
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "key".to_owned()),
        }),
        "oauth" => {
            let platform = rest
                .filter(|r| !r.is_empty())
                .ok_or_else(|| CliError::usage("--auth oauth expects `oauth:PLATFORM`"))?;
            Ok(AuthKind::OAuth { platform })
        }
        _ => Err(CliError::usage(format!(
            "invalid --auth `{raw}`: expected bearer, api-key, api-key-header, \
             header:NAME[:PREFIX], query[:PARAM], or oauth:PLATFORM"
        ))),
    }
}

pub(crate) fn parse_header(spec: &str, require_value: bool) -> Result<(String, String), CliError> {
    let (name, value) = spec
        .split_once(':')
        .ok_or_else(|| CliError::usage(format!("--header expects `Name: value`, got `{spec}`")))?;
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty() || (require_value && value.is_empty()) {
        return Err(CliError::usage(format!(
            "--header needs both a name and a value, got `{spec}`"
        )));
    }
    Ok((name.to_owned(), value.to_owned()))
}

pub(crate) fn apply_query_credential(url: &mut String, p: &Provider, secret: &str) {
    if let AuthKind::QueryParam { param } = &p.auth {
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push(sep);
        url.push_str(param);
        url.push('=');
        url.push_str(&net::url_encode(secret));
    }
}

pub(crate) fn resolve_add(a: &AddArgs) -> Result<Provider, CliError> {
    let template = match &a.from_catalog {
        Some(t) => Some(catalog().get(t).ok_or_else(|| {
            let mut e = CliError::usage(format!("no catalogue entry named `{t}`"));
            e = match load_error() {
                Some(err) => e.with_detail(format!("catalogue failed to load: {err}")),
                None => e.with_detail(format!(
                    "the catalogue has {} entries; common ids: openai, anthropic, google, \
                     openrouter, deepseek, groq",
                    catalog().len()
                )),
            };
            e
        })?),
        None => catalog().get(&a.target),
    };

    let dialect_flag = match &a.dialect {
        Some(d) => Some(parse_choice(
            "--dialect",
            d,
            &all_labels(&Dialect::ALL),
            Dialect::parse,
        )?),
        None => None,
    };

    let positional_is_dialect =
        template.is_none() && dialect_flag.is_none() && Dialect::parse(&a.target).is_some();
    let id = if let Some(id) = &a.id {
        id.clone()
    } else if let Some(t) = template {
        t.id.clone()
    } else if positional_is_dialect {
        return Err(CliError::usage(format!(
            "`{}` names a dialect, not a provider id; pass --id <name> to say what this \
             endpoint should be called",
            a.target
        )));
    } else {
        a.target.clone()
    };
    check_id(&id)?;

    let dialect = dialect_flag
        .or_else(|| template.map(|t| t.dialect))
        .unwrap_or(Dialect::OpenAi);

    let base_url = a
        .base_url
        .clone()
        .or_else(|| template.map(|t| t.base_url.clone()))
        .ok_or_else(|| {
            CliError::usage(format!(
                "`{}` matches no catalogue entry, so there is no base URL to copy: pass \
                 --base-url https://... (and optionally --dialect open-ai)",
                a.target
            ))
        })?;
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(CliError::usage(format!(
            "--base-url must start with http:// or https://, got `{base_url}`"
        )));
    }

    let mut p = match template {
        Some(t) => t.to_provider(),
        None => Provider::new(&id, dialect, &base_url),
    };
    p.id = ProviderId::from(id);
    p.dialect = dialect;
    p.base_url = base_url;
    if let Some(label) = &a.label {
        p.label = Some(label.clone());
    }
    if let Some(auth) = &a.auth {
        p.auth = parse_auth(auth)?;
    }
    for cap in &a.capability {
        let cap: Capability = parse_choice(
            "--capability",
            cap,
            &capability_choices(),
            Capability::parse,
        )?;
        if !p.capabilities.contains(&cap) {
            p.capabilities.push(cap);
        }
    }
    for h in &a.header {
        let (name, value) = parse_header(h, true)?;
        p.headers.insert(name, value);
    }
    if let Some(strategy) = &a.key_strategy {
        p.key_strategy = parse_choice(
            "--key-strategy",
            strategy,
            &all_labels(&KeyStrategy::ALL),
            KeyStrategy::parse,
        )?;
    }
    if let Some(scope) = &a.cooldown_scope {
        p.cooldown_scope = parse_choice(
            "--cooldown-scope",
            scope,
            &all_labels(&CooldownScope::ALL),
            CooldownScope::parse,
        )?;
    }
    if let Some(ms) = a.connect_timeout_ms {
        p.connect_timeout_ms = ms;
    }
    if let Some(ms) = a.ttfb_timeout_ms {
        p.ttfb_timeout_ms = ms;
    }
    if let Some(ms) = a.idle_timeout_ms {
        p.idle_timeout_ms = ms;
    }
    if let Some(ms) = a.total_timeout_ms {
        p.total_timeout_ms = ms;
    }
    Ok(p)
}

fn add(ctx: &Ctx, a: AddArgs) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let p = resolve_add(&a)?;
    if cfg.providers.iter().any(|e| e.id.as_str() == p.id.as_str()) {
        return Err(CliError::validation(format!(
            "provider `{}` already exists; nothing was written",
            p.id
        ))
        .with_detail(format!(
            "inspect it with `mr provider show {}`, or pass --id to name the new one",
            p.id
        )));
    }
    let human = vec![
        format!(
            "provider `{}` added: dialect {}, base {}",
            p.id,
            serde_label(&p.dialect),
            p.base_url
        ),
        format!("next: mr account add {} --secret-stdin", p.id),
    ];
    let doc = serde_json::to_value(&p)
        .map_err(|e| CliError::failure(format!("cannot serialise the provider: {e}")))?;
    cfg.providers.push(p);
    let out = ctx.save(&cfg)?;
    ctx.finish(&out, human, doc)
}

fn status(p: &Provider) -> &'static str {
    if !p.enabled {
        return "disabled";
    }
    let has_secret = p
        .accounts
        .iter()
        .any(|a| a.enabled && (a.secret_ref.is_some() || a.oauth_ref.is_some()));
    if has_secret {
        "ready"
    } else {
        "no credential"
    }
}

fn status_cell(enabled_color: bool, p: &Provider) -> String {
    let s = status(p);
    if !enabled_color {
        return s.to_owned();
    }
    match s {
        "ready" => paint(true, "32", s),
        "disabled" => paint(true, "90", s),
        _ => paint(true, "33", s),
    }
}

fn list(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    if ctx.json {
        let rows: Vec<serde_json::Value> = cfg
            .providers
            .iter()
            .map(|p| serde_json::to_value(p).unwrap_or(serde_json::Value::Null))
            .collect();
        return crate::output::print_json(&rows);
    }
    let color = crate::output::use_color();
    let mut t = Table::new(["ID", "DIALECT", "BASE URL", "ACCOUNTS", "MODELS", "STATUS"]);
    for p in &cfg.providers {
        t.row(vec![
            p.id.as_str().to_owned(),
            serde_label(&p.dialect),
            p.base_url.clone(),
            p.accounts.iter().filter(|a| a.enabled).count().to_string(),
            p.models.len().to_string(),
            status_cell(color, p),
        ]);
    }
    t.print();
    if cfg.providers.is_empty() {
        say("no providers yet; start with `mr provider add openai`");
    }
    Ok(())
}

fn set_plan(
    ctx: &Ctx,
    id: &str,
    plan_id: &str,
    models: Vec<String>,
    clear: bool,
    label: Option<String>,
) -> Result<(), CliError> {
    let plan_id = plan_id.trim();
    if plan_id.is_empty() {
        return Err(CliError::validation("a plan name cannot be empty"));
    }
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, id)?;
    let provider_id = p.id.clone();
    let model_set = crate::account::parse_model_patterns(&models);
    if clear {
        let before = p.model_plans.len();
        p.model_plans.retain(|plan| plan.id != plan_id);
        if p.model_plans.len() == before {
            return Err(CliError::validation(format!(
                "provider `{provider_id}` has no plan `{plan_id}` to remove"
            )));
        }
        let orphans: Vec<String> = p
            .accounts
            .iter()
            .filter(|a| a.model_plan.as_deref() == Some(plan_id))
            .map(|a| a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned()))
            .collect();
        let human = if orphans.is_empty() {
            format!("plan `{plan_id}` removed from provider `{provider_id}`")
        } else {
            format!(
                "plan `{plan_id}` removed from provider `{provider_id}`; {} account(s) \
                 that named it are now un-gated: {}",
                orphans.len(),
                orphans.join(", ")
            )
        };
        let doc = serde_json::json!({
            "provider": provider_id,
            "plan": plan_id,
            "cleared": true,
        });
        let out = ctx.save(&cfg)?;
        return ctx.finish(&out, vec![human], doc);
    }
    let entry = mr_core::model::ModelPlan {
        id: plan_id.to_owned(),
        label,
        models: model_set,
    };
    if let Some(existing) = p.model_plans.iter_mut().find(|plan| plan.id == plan_id) {
        *existing = entry.clone();
    } else {
        p.model_plans.push(entry.clone());
    }
    let on_it: Vec<String> = p
        .accounts
        .iter()
        .filter(|a| a.model_plan.as_deref() == Some(plan_id))
        .map(|a| a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned()))
        .collect();
    let models_line = if entry.models.is_empty() {
        "(nothing)".to_owned()
    } else {
        entry.models.join(", ")
    };
    let human = if on_it.is_empty() {
        format!(
            "plan `{plan_id}` on provider `{provider_id}` now allows: {models_line} \
             (no account names it yet; `mr account add {provider_id} --plan {plan_id}` does)"
        )
    } else {
        format!(
            "plan `{plan_id}` on provider `{provider_id}` now allows: {models_line}; accounts on it: {}",
            on_it.join(", ")
        )
    };
    let doc = serde_json::json!({
        "provider": provider_id,
        "plan": entry,
    });
    let out = ctx.save(&cfg)?;
    ctx.finish(&out, vec![human], doc)
}

fn plans(ctx: &Ctx, id: &str) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, id)?;
    if ctx.json {
        return crate::output::print_json(&p.model_plans);
    }
    if p.model_plans.is_empty() {
        say(format!(
            "provider `{}` has no model plans; define one with `mr provider plan {} <name> --allow <models>`",
            p.id, p.id
        ));
        return Ok(());
    }
    let mut t = Table::new(["PLAN", "LABEL", "MODELS", "ACCOUNTS"]);
    for plan in &p.model_plans {
        let on_it: Vec<String> = p
            .accounts
            .iter()
            .filter(|a| a.model_plan.as_deref() == Some(plan.id.as_str()))
            .map(|a| a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned()))
            .collect();
        t.row(vec![
            plan.id.clone(),
            plan.label.clone().unwrap_or_default(),
            if plan.models.is_empty() {
                "(nothing)".to_owned()
            } else {
                plan.models.join(", ")
            },
            if on_it.is_empty() {
                "-".to_owned()
            } else {
                on_it.join(", ")
            },
        ]);
    }
    t.print();
    Ok(())
}

fn show(ctx: &Ctx, id: &str) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, id)?;
    if ctx.json {
        return crate::output::print_json(p);
    }
    let color = crate::output::use_color();
    let mut t = Table::new(["FIELD", "VALUE"]);
    let auth = serde_json::to_string(&p.auth).unwrap_or_else(|_| "?".to_owned());
    let accounts: Vec<String> = p
        .accounts
        .iter()
        .map(|a| {
            format!(
                "{} ({}, priority {})",
                a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned()),
                if a.enabled { "enabled" } else { "disabled" },
                a.priority
            )
        })
        .collect();
    t.row(vec!["id".to_owned(), p.id.as_str().to_owned()]);
    t.row(vec![
        "label".to_owned(),
        p.label.clone().unwrap_or_default(),
    ]);
    t.row(vec!["dialect".to_owned(), serde_label(&p.dialect)]);
    t.row(vec!["base_url".to_owned(), p.base_url.clone()]);
    t.row(vec!["auth".to_owned(), auth]);
    t.row(vec![
        "capabilities".to_owned(),
        p.capabilities
            .iter()
            .map(|c| c.as_str().to_owned())
            .collect::<Vec<_>>()
            .join(", "),
    ]);
    t.row(vec![
        "key_strategy".to_owned(),
        serde_label(&p.key_strategy),
    ]);
    t.row(vec![
        "cooldown_scope".to_owned(),
        serde_label(&p.cooldown_scope),
    ]);
    t.row(vec!["status".to_owned(), status_cell(color, p)]);
    t.row(vec![
        "accounts".to_owned(),
        if accounts.is_empty() {
            "(none)".to_owned()
        } else {
            accounts.join(", ")
        },
    ]);
    t.row(vec![
        "models".to_owned(),
        match &p.models_synced_at {
            Some(ts) => format!("{} (synced {})", p.models.len(), ts),
            None => format!("{} (never synced)", p.models.len()),
        },
    ]);
    if let Some(note) = &p.note {
        t.row(vec!["note".to_owned(), note.clone()]);
    }
    t.print();
    Ok(())
}

fn set_enabled(ctx: &Ctx, id: &str, enabled: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    require_provider_mut(&mut cfg, id)?.enabled = enabled;
    let verb = if enabled { "enabled" } else { "disabled" };
    let doc = serde_json::json!({ "id": id, "enabled": enabled });
    let out = ctx.save(&cfg)?;
    ctx.finish(&out, vec![format!("provider `{id}` {verb}")], doc)
}

fn remove(ctx: &Ctx, id: &str, _force: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let Some(report) = cfg.remove_provider(id) else {
        let _ = require_provider(&cfg, id)?;
        unreachable!()
    };

    let mut human = vec![format!("provider `{id}` removed")];
    if report.dropped_steps > 0 {
        human.push(format!("{} combo step(s) dropped with it", report.dropped_steps));
    }
    if !report.dropped_combos.is_empty() {
        human.push(format!(
            "{} empty combo(s) dropped ({})",
            report.dropped_combos.len(),
            report.dropped_combos.join(", ")
        ));
    }
    if report.dropped_aliases > 0 {
        human.push(format!("{} alias(es) dropped with it", report.dropped_aliases));
    }
    if report.cleared_defaults > 0 {
        human.push(format!(
            "{} routing default(s) cleared",
            report.cleared_defaults
        ));
    }

    let out = ctx.save(&cfg)?;

    if let Ok(store) = mr_core::store::Store::open(&mr_core::config::database_path()) {
        let _ = store.delete_provider_state(id, &report.oauth_refs);
    }

    let mut removed_secrets = 0usize;
    let mut vault = ctx.vault()?;
    for secret_id in vault.ids() {
        if (secret_id == provider_secret_id(id)
            || secret_id.starts_with(&format!("provider/{id}/")))
            && vault.delete(&secret_id)
        {
            removed_secrets += 1;
        }
    }
    if removed_secrets > 0 {
        vault.flush().map_err(|e| {
            CliError::failure(format!(
                "provider removed from the configuration, but the vault could not be rewritten: {e}"
            ))
        })?;
        human.push(format!("{removed_secrets} vault entr(y/ies) deleted"));
    }

    let doc = serde_json::json!({
        "id": id,
        "removed": true,
        "steps_dropped": report.dropped_steps,
        "combos_dropped": report.dropped_combos,
        "aliases_dropped": report.dropped_aliases,
        "defaults_cleared": report.cleared_defaults,
        "vault_entries_deleted": removed_secrets,
    });
    ctx.finish(&out, human, doc)
}

fn rename(ctx: &Ctx, old_id: &str, new_id: &str) -> Result<(), CliError> {
    check_id(new_id)?;
    let mut cfg = ctx.load()?;
    let report = cfg
        .rename_provider(old_id, new_id)
        .map_err(|e| CliError::validation(e.to_string()))?;

    let mut oauth_vault_renames: Vec<(String, String)> = Vec::new();
    let store = mr_core::store::Store::open(&mr_core::config::database_path()).ok();
    if let (Some(store), Some(provider)) = (
        store.as_ref(),
        cfg.providers.iter().find(|p| p.id.as_str() == new_id),
    ) {
        let old_prefix = format!("provider/{old_id}/");
        for account in &provider.accounts {
            if let Some(oauth_id) = &account.oauth_ref {
                if let Ok(Some(record)) = store.get_oauth_credential(oauth_id) {
                    if let Some(rest) = record.vault_ref.strip_prefix(&old_prefix) {
                        let new_ref = format!("provider/{new_id}/{rest}");
                        oauth_vault_renames.push((record.vault_ref, new_ref));
                    }
                }
            }
        }
    }

    let mut vault = ctx.vault()?;
    let mut migrated_old_refs: Vec<String> = Vec::new();
    for (old_ref, new_ref) in report
        .vault_renames
        .iter()
        .chain(oauth_vault_renames.iter())
    {
        if let Some(secret) = vault
            .get(old_ref)
            .map_err(|e| CliError::failure(format!("could not read vault secret {old_ref}: {e}")))?
        {
            vault.put(new_ref, &secret).map_err(|e| {
                CliError::failure(format!("could not write vault secret {new_ref}: {e}"))
            })?;
            migrated_old_refs.push(old_ref.clone());
        }
    }
    if !migrated_old_refs.is_empty() {
        vault.flush().map_err(|e| {
            CliError::failure(format!("could not write migrated vault secrets: {e}"))
        })?;
    }

    let out = ctx.save(&cfg)?;

    if let Some(store) = store.as_ref() {
        let _ = store.rename_provider(old_id, new_id, &oauth_vault_renames);
    }
    if !migrated_old_refs.is_empty() {
        for old_ref in &migrated_old_refs {
            vault.delete(old_ref);
        }
        let _ = vault.flush();
    }

    let mut human = vec![format!("provider `{old_id}` renamed to `{new_id}`")];
    if report.updated_steps > 0 {
        human.push(format!("{} combo step(s) updated", report.updated_steps));
    }
    if report.updated_aliases > 0 {
        human.push(format!("{} alias(es) updated", report.updated_aliases));
    }
    if report.updated_defaults > 0 {
        human.push(format!(
            "{} routing default(s) updated",
            report.updated_defaults
        ));
    }
    if report.updated_keys > 0 {
        human.push(format!("{} client key(s) updated", report.updated_keys));
    }
    if !migrated_old_refs.is_empty() {
        human.push(format!(
            "{} vault entr(y/ies) migrated",
            migrated_old_refs.len()
        ));
    }
    let doc = serde_json::to_value(&report)
        .map_err(|e| CliError::failure(format!("cannot serialise rename report: {e}")))?;
    ctx.finish(&out, human, doc)
}

pub(crate) mod net {
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::client::legacy::connect::HttpConnector;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    use crate::output::CliError;

    pub type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;

    const MAX_BODY: usize = 16 * 1024;
    pub const CATALOGUE_MAX_BODY: usize = 8 * 1024 * 1024;

    pub struct Reply {
        pub status: http::StatusCode,
        pub body: String,
        pub elapsed: Duration,
    }

    pub fn client() -> &'static HttpClient {
        static CLIENT: OnceLock<HttpClient> = OnceLock::new();
        CLIENT.get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let mut tls = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            let mut http = HttpConnector::new();
            http.set_nodelay(true);
            http.enforce_http(false);
            let https = hyper_rustls::HttpsConnector::from((http, Arc::new(tls)));
            Client::builder(TokioExecutor::new())
                .http2_only(false)
                .build(https)
        })
    }

    pub fn url_encode(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => {
                    const HEX: &[u8; 16] = b"0123456789ABCDEF";
                    out.push('%');
                    out.push(HEX[(b >> 4) as usize] as char);
                    out.push(HEX[(b & 0x0f) as usize] as char);
                }
            }
        }
        out
    }

    pub(crate) fn shown(url: &str) -> &str {
        match url.find(['?', '#']) {
            Some(cut) => &url[..cut],
            None => url,
        }
    }

    pub(crate) fn default_content_type(
        headers: &[(String, String)],
        has_body: bool,
    ) -> Option<&'static str> {
        if !has_body
            || headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            return None;
        }
        Some("application/json")
    }

    pub async fn request(
        client: &HttpClient,
        method: http::Method,
        url: &str,
        headers: &[(String, String)],
        body: Option<Bytes>,
        timeout: Duration,
    ) -> Result<Reply, CliError> {
        request_bounded(client, method, url, headers, body, timeout, MAX_BODY).await
    }

    pub async fn request_bounded(
        client: &HttpClient,
        method: http::Method,
        url: &str,
        headers: &[(String, String)],
        body: Option<Bytes>,
        timeout: Duration,
        max_body: usize,
    ) -> Result<Reply, CliError> {
        use http::{header, HeaderName, HeaderValue, Request};

        let uri: http::Uri = url
            .parse()
            .map_err(|e| CliError::validation(format!("not a usable URL: {} ({e})", shown(url))))?;
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(value) = default_content_type(headers, body.is_some()) {
            req = req.header(header::CONTENT_TYPE, value);
        }
        for (name, value) in headers {
            let n = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| CliError::validation(format!("invalid header name `{name}`")))?;
            let v = HeaderValue::from_str(value).map_err(|_| {
                CliError::validation(format!(
                    "value for header `{name}` contains characters that cannot go on the wire"
                ))
            })?;
            req = req.header(n, v);
        }
        let payload: Bytes = body.unwrap_or_default();
        let req = req
            .body(Full::new(payload))
            .map_err(|e| CliError::failure(format!("cannot build the request: {e}")))?;

        let started = Instant::now();
        let target = shown(url);
        let resp = tokio::time::timeout(timeout, client.request(req))
            .await
            .map_err(|_| {
                CliError::failure(format!(
                    "timed out after {}ms waiting for {target}",
                    timeout.as_millis()
                ))
            })?
            .map_err(|e| CliError::failure(format!("cannot reach {target}: {e}")))?;
        let status = resp.status();
        let mut body = resp.into_body();

        let mut collected: Vec<u8> = Vec::with_capacity(1024);
        while collected.len() < max_body {
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(CliError::failure(format!(
                    "timed out reading the body from {target}"
                )));
            }
            let frame = tokio::time::timeout(left, body.frame())
                .await
                .map_err(|_| {
                    CliError::failure(format!("timed out reading the body from {target}"))
                })?
                .transpose()
                .map_err(|e| {
                    CliError::failure(format!("reading the response from {target}: {e}"))
                })?;
            let Some(frame) = frame else { break };
            if let Ok(data) = frame.into_data() {
                let take = (max_body - collected.len()).min(data.len());
                collected.extend_from_slice(&data[..take]);
            }
        }
        Ok(Reply {
            status,
            body: String::from_utf8_lossy(&collected).into_owned(),
            elapsed: started.elapsed(),
        })
    }
}

pub(crate) fn credential(ctx: &Ctx, p: &Provider) -> Result<String, CliError> {
    let vault = ctx.vault()?;
    if p.accounts.is_empty() {
        return Err(CliError::not_found(format!(
            "provider `{}` has no credential: add one with `mr account add {} --secret-stdin`",
            p.id, p.id
        )));
    }
    let mut missing = Vec::new();
    for a in p.accounts.iter().filter(|a| a.enabled) {
        match &a.secret_ref {
            Some(secret_id) => match vault.get(secret_id) {
                Ok(Some(s)) if !s.is_empty() => return Ok(s),
                Ok(_) => missing.push(format!(
                    "account {}: `{secret_id}` is referenced but not stored",
                    a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned())
                )),
                Err(e) => return Err(CliError::from(e)),
            },
            None => missing.push(format!(
                "account {}: no credential attached",
                a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned())
            )),
        }
    }
    let provider_wide = provider_secret_id(p.id.as_str());
    if vault.contains(&provider_wide) {
        if let Ok(Some(s)) = vault.get(&provider_wide) {
            if !s.is_empty() {
                return Ok(s);
            }
        }
    }
    if matches!(p.auth, AuthKind::OAuth { .. }) {
        return Err(CliError::failure(format!(
            "`{}` is an OAuth provider and has no stored credential for the CLI to use; the CLI \
             cannot mint an OAuth session — sign in through the panel instead",
            p.id
        ))
        .with_detail("see docs/providers.md for the login flow"));
    }
    Err(
        CliError::not_found(format!("provider `{}` has no usable credential", p.id))
            .with_details(missing)
            .with_detail(format!(
                "add one with `mr account add {} --secret-stdin`",
                p.id
            )),
    )
}

pub(crate) fn auth_headers(p: &Provider, secret: &str) -> Result<Vec<(String, String)>, CliError> {
    Ok(match &p.auth {
        AuthKind::Bearer | AuthKind::OAuth { .. } => {
            vec![("authorization".to_owned(), format!("Bearer {secret}"))]
        }
        AuthKind::ApiKeyHeader { header } => {
            vec![(header.clone(), secret.to_owned())]
        }
        AuthKind::Header { name, prefix } => {
            vec![(name.clone(), format!("{prefix}{secret}"))]
        }
        AuthKind::QueryParam { .. } => Vec::new(),
        AuthKind::Modal => {
            let (key, token_secret) = secret.split_once('.').ok_or_else(|| {
                CliError::validation("Modal credential must be the Token ID.Token Secret pair")
            })?;
            vec![
                ("modal-key".to_owned(), key.to_owned()),
                ("modal-secret".to_owned(), token_secret.to_owned()),
            ]
        }
    })
}

enum ProbeKind {
    Chat,
    Messages,
    Responses,
    Google,
}

fn probe_kind(d: Dialect) -> ProbeKind {
    match d {
        Dialect::Anthropic => ProbeKind::Messages,
        Dialect::Google | Dialect::GoogleAiStudio => ProbeKind::Google,
        Dialect::Codex => ProbeKind::Responses,
        _ => ProbeKind::Chat,
    }
}

fn join(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn probe_body(kind: &ProbeKind, model: &str) -> String {
    match kind {
        ProbeKind::Chat | ProbeKind::Responses => serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "ping"}],
        })
        .to_string(),
        ProbeKind::Messages => serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}],
        })
        .to_string(),
        ProbeKind::Google => serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "ping"}]}],
        })
        .to_string(),
    }
}

fn probe_path(kind: &ProbeKind, model: &str) -> String {
    match kind {
        ProbeKind::Chat => "/chat/completions".to_owned(),
        ProbeKind::Messages => "/messages".to_owned(),
        ProbeKind::Responses => "/responses".to_owned(),
        ProbeKind::Google => format!("/models/{}:generateContent", net::url_encode(model)),
    }
}

async fn test(ctx: &Ctx, id: &str, model: Option<&str>) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, id)?.clone();
    let secret = credential(ctx, &p)?;
    let headers = auth_headers(&p, &secret)?;

    let (method, mut url, body) = match (model, probe_kind(p.dialect)) {
        (None, _) => (Method::GET, join(&p.base_url, "/models"), None),
        (Some(m), kind) => (
            Method::POST,
            join(&p.base_url, &probe_path(&kind, m)),
            Some(probe_body(&kind, m)),
        ),
    };
    apply_query_credential(&mut url, &p, &secret);
    let shown_url = if secret.len() >= 6 {
        url.replace(&net::url_encode(&secret), "REDACTED")
            .replace(secret.as_str(), "REDACTED")
    } else {
        url.clone()
    };

    let reply = net::request(
        net::client(),
        method.clone(),
        &url,
        &headers,
        body.map(Bytes::from),
        std::time::Duration::from_millis(15_000),
    )
    .await?;

    let redacted = redact_text(&reply.body);
    let truncated: String = redacted.chars().take(600).collect();
    let ok = reply.status.is_success();
    let listed_models = if !ok || model.is_some() {
        None
    } else {
        serde_json::from_str::<serde_json::Value>(&reply.body)
            .ok()
            .and_then(|v| {
                v.get("data")
                    .or_else(|| v.get("models"))
                    .and_then(|arr| arr.as_array())
                    .map(Vec::len)
            })
    };

    let verdict = if ok {
        match listed_models {
            Some(n) => format!("OK — authenticated, {n} models listed"),
            None => "OK — authenticated".to_owned(),
        }
    } else {
        match reply.status.as_u16() {
            401 | 403 => "FAIL — the credential was rejected".to_owned(),
            404 => "FAIL — endpoint not found; check base_url".to_owned(),
            429 => "FAIL — rate limited (the credential itself was accepted)".to_owned(),
            500..=599 => "FAIL — upstream error".to_owned(),
            _ => "FAIL".to_owned(),
        }
    };

    if ctx.json {
        crate::output::print_json(&serde_json::json!({
            "id": id,
            "method": method.as_str(),
            "url": shown_url,
            "status": reply.status.as_u16(),
            "ok": ok,
            "latency_ms": reply.elapsed.as_millis(),
            "models": listed_models,
            "outcome": verdict,
            "body": truncated,
        }))?;
    } else {
        let mut t = Table::new(["FIELD", "VALUE"]);
        t.row(vec![
            "endpoint".to_owned(),
            format!("{} {shown_url}", method.as_str()),
        ]);
        t.row(vec![
            "status".to_owned(),
            format!(
                "{} {}",
                reply.status.as_u16(),
                reply.status.canonical_reason().unwrap_or("")
            ),
        ]);
        t.row(vec![
            "latency".to_owned(),
            format!("{}ms", reply.elapsed.as_millis()),
        ]);
        let color = crate::output::use_color();
        let painted = if ok {
            paint(color, "32", &verdict)
        } else {
            paint(color, "31", &verdict)
        };
        t.row(vec!["outcome".to_owned(), painted]);
        if !truncated.trim().is_empty() {
            t.row(vec!["body".to_owned(), truncated]);
        }
        t.print();
    }

    if !ok {
        return Err(CliError::failure(format!(
            "provider `{id}` probe failed: HTTP {}",
            reply.status.as_u16()
        ))
        .with_detail(verdict));
    }
    Ok(())
}
