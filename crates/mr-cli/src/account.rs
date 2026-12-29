use std::io::{IsTerminal, Read};

use clap::Subcommand;

use mr_core::model::{Account, Provider};
use mr_core::secret::{account_secret_id, looks_like_a_credential};

use crate::output::{
    confirm_secret, print_json, require_provider, require_provider_mut, say, warn, CliError, Table,
};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum AccountCmd {
    #[command(
        about = "Add an account and its credential (the secret goes to the vault, never the config)."
    )]
    Add(AddArgs),
    #[command(about = "List a provider's accounts.")]
    List {
        #[arg(help = "Provider id.")]
        provider: String,
    },
    #[command(about = "Remove an account and its vault entry.")]
    Remove {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(
            long,
            help = "Remove it even if it is the provider's last enabled account."
        )]
        force: bool,
    },
    #[command(about = "Re-enable a disabled account.")]
    Enable {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
    },
    #[command(about = "Disable an account without deleting it.")]
    Disable {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
    },
    #[command(
        about = "Change the account's priority (lower is tried first under the priority strategy)."
    )]
    SetPriority {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(help = "New priority; lower numbers are tried first.")]
        priority: i32,
    },
    #[command(
        about = "Put the account on one of the provider's named model plans, or clear the plan.",
        long_about = "Put the account on one of the provider's named model plans, or clear the plan.\n\nA plan (`mr provider plan`) names the model set a tier serves; an account on a plan may serve only that set, and an account with no plan serves every model the provider lists. `--clear` returns the account to no plan."
    )]
    SetPlan {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(
            help = "Plan id as defined with `mr provider plan <provider> <plan> --allow ...`."
        )]
        plan: Option<String>,
        #[arg(
            long,
            conflicts_with = "plan",
            help = "Remove the account's plan; the account serves every model again."
        )]
        clear: bool,
    },
    #[command(
        about = "Declare the account's remaining credit, in US dollars.",
        long_about = "Declare the account's remaining credit, in US dollars.\n\nFine-tuning only starts a job on an account known to hold more than $15, and most providers do not publish a dollar balance the router can read. Declaring it here is how an OpenAI-style account becomes eligible; `--clear` returns it to \"unknown\"."
    )]
    SetCredit {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(
            long,
            help = "Remaining balance in US dollars, for example `25` or `12.50`."
        )]
        usd: Option<f64>,
        #[arg(
            long,
            conflicts_with = "usd",
            help = "Forget the declared balance instead of setting one."
        )]
        clear: bool,
    },
    #[command(
        about = "Add a tag to an account.",
        long_about = "Add a tag to an account.\n\nA tag is a short free-text note. Two spellings are special: a tag that names a person configured with `mr person add` sends this account through that person's proxy, and a combo step can select accounts by tag with `--accounts tag:<name>`."
    )]
    Tag {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(required = true, help = "Tags to add; repeat for more than one.")]
        tags: Vec<String>,
    },
    #[command(about = "Remove a tag from an account.")]
    Untag {
        #[arg(help = "Provider id.")]
        provider: String,
        #[arg(help = "Account id or label.")]
        account: String,
        #[arg(required = true, help = "Tags to remove; repeat for more than one.")]
        tags: Vec<String>,
    },
}

#[derive(clap::Args, Debug)]
pub struct AddArgs {
    #[arg(help = "Provider id.")]
    pub provider: String,
    #[arg(long, help = "Label for the new account (defaults to `account-<n>`).")]
    pub label: Option<String>,
    #[arg(
        long,
        visible_alias = "key",
        help = "The credential itself, passed on the command line (visible to `ps`; prefer --secret-stdin)."
    )]
    pub secret: Option<String>,
    #[arg(long, help = "Read the credential from standard input.")]
    pub secret_stdin: bool,
    #[arg(
        long,
        value_name = "VAR",
        help = "Read the credential from this environment variable."
    )]
    pub secret_env: Option<String>,
    #[arg(long, help = "Selection priority; lower is tried first (default 0).")]
    pub priority: Option<i32>,
    #[arg(
        long,
        help = "Relative weight for weighted selection (default 0 = unweighted)."
    )]
    pub weight: Option<u32>,
    #[arg(long, help = "Email or login this credential belongs to.")]
    pub identity: Option<String>,
    #[arg(
        long,
        value_name = "USD",
        help = "Remaining credit in US dollars; fine-tuning only spends an account known to hold more than $15."
    )]
    pub credit_usd: Option<f64>,
    #[arg(
        long = "tag",
        value_name = "TAG",
        help = "Tag the account, for example the person it belongs to; repeat for more than one."
    )]
    pub tags: Vec<String>,
    #[arg(
        long = "model-allow",
        value_name = "MODEL",
        help = "Restrict this account to these model ids or prefix patterns; repeat for more than one. A single trailing `*` is a prefix wildcard, and blank means all models are allowed."
    )]
    pub models_allow: Vec<String>,
    #[arg(
        long = "model-deny",
        value_name = "MODEL",
        help = "Block these model ids or prefix patterns for this account; repeat for more than one. Blocked patterns always win over allowed patterns."
    )]
    pub models_deny: Vec<String>,
    #[arg(
        long = "plan",
        value_name = "PLAN",
        help = "Put this account on one of the provider's named model plans (see `mr provider plan`), which allows exactly that plan's models."
    )]
    pub model_plan: Option<String>,
}

pub async fn run(cmd: AccountCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        AccountCmd::Add(a) => add(ctx, a),
        AccountCmd::List { provider } => list(ctx, &provider),
        AccountCmd::Remove {
            provider,
            account,
            force,
        } => remove(ctx, &provider, &account, force),
        AccountCmd::Enable { provider, account } => set_enabled(ctx, &provider, &account, true),
        AccountCmd::Disable { provider, account } => set_enabled(ctx, &provider, &account, false),
        AccountCmd::SetPriority {
            provider,
            account,
            priority,
        } => set_priority(ctx, &provider, &account, priority),
        AccountCmd::SetPlan {
            provider,
            account,
            plan,
            clear,
        } => set_plan(ctx, &provider, &account, plan.as_deref(), clear),
        AccountCmd::SetCredit {
            provider,
            account,
            usd,
            clear,
        } => set_credit(ctx, &provider, &account, usd, clear),
        AccountCmd::Tag {
            provider,
            account,
            tags,
        } => edit_tags(ctx, &provider, &account, &tags, true),
        AccountCmd::Untag {
            provider,
            account,
            tags,
        } => edit_tags(ctx, &provider, &account, &tags, false),
    }
}

fn read_secret(
    args: &AddArgs,
    mut stdin: impl Read,
    interactive: bool,
) -> Result<String, CliError> {
    let sources =
        args.secret.is_some() as u8 + args.secret_stdin as u8 + args.secret_env.is_some() as u8;
    if sources == 0 {
        return Err(CliError::usage(format!(
            "no credential given for provider `{}`",
            args.provider
        ))
        .with_detail("choose one of:")
        .with_details(vec![
            "mr account add <provider> --secret-stdin   (recommended: paste, then Ctrl-D)"
                .to_owned(),
            "mr account add <provider> --secret-env VAR (read from the environment)".to_owned(),
            "mr account add <provider> --secret VALUE   (visible in `ps`; discouraged)".to_owned(),
        ]));
    }
    if sources > 1 {
        return Err(CliError::usage(
            "--secret, --secret-stdin and --secret-env are mutually exclusive",
        ));
    }

    let secret = if let Some(s) = &args.secret {
        warn("--secret puts the credential on the command line where `ps` can see it; prefer --secret-stdin");
        s.clone()
    } else if let Some(var) = &args.secret_env {
        std::env::var(var)
            .map_err(|_| CliError::validation(format!("environment variable `{var}` is not set")))?
    } else {
        read_secret_from_stdin(&mut stdin, interactive)?
    };

    let secret = secret.trim();
    if secret.is_empty() {
        return Err(CliError::validation("the credential is empty"));
    }
    if secret.chars().any(char::is_control) {
        return Err(CliError::validation(
            "the credential contains a control character (a newline or tab), so more than one \
             line was pasted; nothing was written",
        )
        .with_detail("paste only the key itself, then press Enter once"));
    }
    Ok(secret.to_owned())
}

fn read_secret_from_stdin(stdin: &mut impl Read, interactive: bool) -> Result<String, CliError> {
    if !interactive {
        let mut buf = String::new();
        std::io::Read::read_to_string(stdin, &mut buf).map_err(|e| {
            CliError::failure(format!("cannot read the credential from stdin: {e}"))
        })?;
        return Ok(buf.trim_end_matches(['\n', '\r']).to_owned());
    }

    #[cfg(unix)]
    {
        let fd = libc::STDIN_FILENO;
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } == 0 {
            let original = term;
            term.c_lflag &= !libc::ECHO;
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
            eprint!("Paste the credential, then press Enter (input is hidden): ");
            let mut line = String::new();
            let read = std::io::BufRead::read_line(
                &mut std::io::BufReader::new(std::io::stdin()),
                &mut line,
            );
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
            eprintln!();
            read.map_err(|e| {
                CliError::failure(format!("cannot read the credential from the terminal: {e}"))
            })?;
            return Ok(line.trim_end_matches(['\n', '\r']).to_owned());
        }
    }

    eprintln!("warning: this terminal cannot hide input, so the credential was echoed as typed");
    let mut buf = String::new();
    std::io::Read::read_to_string(stdin, &mut buf)
        .map_err(|e| CliError::failure(format!("cannot read the credential from stdin: {e}")))?;
    Ok(buf.trim_end_matches(['\n', '\r']).to_owned())
}

fn find_account_index(p: &Provider, key: &str) -> Result<usize, CliError> {
    p.accounts
        .iter()
        .position(|a| a.id.as_str() == key)
        .or_else(|| {
            p.accounts
                .iter()
                .position(|a| a.label.as_deref() == Some(key))
        })
        .ok_or_else(|| {
            let known: Vec<String> = p
                .accounts
                .iter()
                .map(|a| {
                    format!(
                        "{} ({})",
                        a.label.clone().unwrap_or_else(|| "?".to_owned()),
                        a.id
                    )
                })
                .collect();
            let mut e = CliError::not_found(format!("provider `{}` has no account `{key}`", p.id));
            if known.is_empty() {
                e = e.with_detail("the provider has no accounts at all");
            } else {
                e = e.with_detail(format!("known accounts: {}", known.join(", ")));
            }
            e
        })
}

fn find_account_mut<'a>(p: &'a mut Provider, key: &str) -> Result<&'a mut Account, CliError> {
    let idx = find_account_index(p, key)?;
    Ok(&mut p.accounts[idx])
}

pub(crate) fn parse_model_patterns(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        for raw in value.split([',', '\n']) {
            let pattern = raw.trim();
            if pattern.is_empty() {
                continue;
            }
            if !out.iter().any(|p: &String| p.eq_ignore_ascii_case(pattern)) {
                out.push(pattern.to_owned());
            }
        }
    }
    out
}

fn add(ctx: &Ctx, args: AddArgs) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let provider_id = args.provider.clone();
    let _ = require_provider(&cfg, &provider_id)?;
    let secret = read_secret(&args, std::io::stdin(), std::io::stdin().is_terminal())?;

    let p = require_provider_mut(&mut cfg, &provider_id)?;
    let label = args
        .label
        .clone()
        .unwrap_or_else(|| format!("account-{}", p.accounts.len() + 1));
    if p.accounts
        .iter()
        .any(|a| a.label.as_deref() == Some(label.as_str()))
    {
        return Err(CliError::validation(format!(
            "provider `{provider_id}` already has an account labelled `{label}`; nothing was written"
        ))
        .with_detail("pass --label to name this one differently"));
    }

    let mut account = Account::new(&label);
    if let Some(priority) = args.priority {
        account.priority = priority;
    }
    if let Some(weight) = args.weight {
        account.weight = weight;
    }
    account.identity = args.identity.clone();
    for tag in &args.tags {
        let tag = tag.trim();
        if tag.is_empty() {
            return Err(CliError::validation("a tag cannot be empty"));
        }
        if !account.has_tag(tag) {
            account.tags.push(tag.to_owned());
        }
    }
    account.models_allow = parse_model_patterns(&args.models_allow);
    account.models_deny = parse_model_patterns(&args.models_deny);
    if let Some(plan) = args
        .model_plan
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        account.model_plan = Some(plan.to_owned());
    }
    if let Some(usd) = args.credit_usd {
        check_credit_usd(usd)?;
        account.credit_usd = Some(usd);
    }

    let secret_id = account_secret_id(&provider_id, account.id.as_str());
    let mut vault = ctx.vault()?;
    vault.put(&secret_id, &secret).map_err(CliError::from)?;
    vault.flush().map_err(CliError::from)?;
    account.secret_ref = Some(secret_id.clone());

    let confirm = confirm_secret(&secret, &label);
    let doc = serde_json::json!({
        "provider": provider_id,
        "account": account,
    });
    p.accounts.push(account);

    let human = vec![
        format!("account `{label}` added to provider `{provider_id}`"),
        confirm,
        "the credential is in the vault; only its reference id is in the config".to_owned(),
    ];
    let out = match ctx.save(&cfg) {
        Ok(out) => out,
        Err(e) => {
            if let Ok(mut vault) = ctx.vault() {
                if vault.delete(&secret_id) {
                    let _ = vault.flush();
                }
            }
            return Err(e);
        }
    };
    ctx.finish(&out, human, doc)
}

fn access_summary(account: &Account) -> String {
    let plan = account
        .model_plan
        .as_deref()
        .map(|plan| format!("plan: {plan}"))
        .unwrap_or_default();
    let lists = match (
        account.models_allow.as_slice(),
        account.models_deny.as_slice(),
    ) {
        ([], []) => String::new(),
        (allow, []) => format!("allow: {}", allow.join(", ")),
        ([], deny) => format!("deny: {}", deny.join(", ")),
        (allow, deny) => {
            format!("allow: {} | deny: {}", allow.join(", "), deny.join(", "))
        }
    };
    match (plan.is_empty(), lists.is_empty()) {
        (true, true) => String::new(),
        (false, true) => plan,
        (true, false) => lists,
        (false, false) => format!("{plan} | {lists}"),
    }
}

fn list(ctx: &Ctx, provider_id: &str) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, provider_id)?;
    if ctx.json {
        return print_json(&p.accounts);
    }
    let mut t = Table::new([
        "LABEL",
        "ID",
        "PRIORITY",
        "ENABLED",
        "CREDENTIAL",
        "IDENTITY",
        "TAGS",
        "MODELS",
    ]);
    for a in &p.accounts {
        let cred = if a.secret_ref.is_some() {
            "vault"
        } else if a.oauth_ref.is_some() {
            "oauth"
        } else {
            "none"
        };
        t.row(vec![
            a.label.clone().unwrap_or_default(),
            a.id.as_str().to_owned(),
            a.priority.to_string(),
            if a.enabled { "yes" } else { "no" }.to_owned(),
            cred.to_owned(),
            a.identity.clone().unwrap_or_default(),
            a.tags.join(","),
            access_summary(a),
        ]);
    }
    t.print();
    if p.accounts.is_empty() {
        say(format!(
            "no accounts on `{provider_id}`; add one with `mr account add {provider_id} --secret-stdin`"
        ));
    }
    Ok(())
}

fn remove(ctx: &Ctx, provider_id: &str, account_key: &str, force: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let (label, secret_ref) = {
        let p = require_provider_mut(&mut cfg, provider_id)?;
        let idx = find_account_index(p, account_key)?;
        let enabled_here = p.accounts.iter().filter(|x| x.enabled).count();
        if p.accounts[idx].enabled && enabled_here == 1 && !force {
            return Err(CliError::validation(format!(
                "`{account_key}` is the only enabled account of `{provider_id}`; removing it would \
                 leave the provider unable to serve a request"
            ))
            .with_detail("re-run with --force to remove it anyway"));
        }
        let a = p.accounts.remove(idx);
        let label = a.label.unwrap_or_else(|| a.id.as_str().to_owned());
        (label, a.secret_ref)
    };

    let mut vault = if secret_ref.is_some() {
        Some(ctx.vault()?)
    } else {
        None
    };

    let out = ctx.save(&cfg)?;

    let mut deleted_vault_entry = false;
    if let (Some(sid), Some(v)) = (&secret_ref, vault.as_mut()) {
        deleted_vault_entry = v.delete(sid);
        if deleted_vault_entry {
            v.flush().map_err(CliError::from)?;
        }
    }

    let label_is_secret = looks_like_a_credential(&label);
    let shown_label = if label_is_secret {
        "<hidden>"
    } else {
        label.as_str()
    };
    let mut human = vec![format!(
        "account `{shown_label}` removed from `{provider_id}`"
    )];
    if deleted_vault_entry {
        human.push("its vault entry was deleted with it".to_owned());
    }
    if label_is_secret {
        human.push("note: the label looked credential-shaped and is not repeated here".to_owned());
    }
    let doc = serde_json::json!({
        "provider": provider_id,
        "account": label,
        "removed": true,
        "vault_entry_deleted": deleted_vault_entry,
    });
    ctx.finish(&out, human, doc)
}

fn set_enabled(
    ctx: &Ctx,
    provider_id: &str,
    account_key: &str,
    enabled: bool,
) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, provider_id)?;
    let a = find_account_mut(p, account_key)?;
    a.enabled = enabled;
    let label = a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned());
    let verb = if enabled { "enabled" } else { "disabled" };
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![format!("account `{label}` {verb} on `{provider_id}`")],
        serde_json::json!({ "provider": provider_id, "account": label, "enabled": enabled }),
    )
}

fn set_priority(
    ctx: &Ctx,
    provider_id: &str,
    account_key: &str,
    priority: i32,
) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, provider_id)?;
    let a = find_account_mut(p, account_key)?;
    let label = a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned());
    a.priority = priority;
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![format!(
            "account `{label}` on `{provider_id}` now has priority {priority}"
        )],
        serde_json::json!({ "provider": provider_id, "account": label, "priority": priority }),
    )
}

fn set_plan(
    ctx: &Ctx,
    provider_id: &str,
    account_key: &str,
    plan: Option<&str>,
    clear: bool,
) -> Result<(), CliError> {
    if plan.is_none() && !clear {
        return Err(CliError::usage(
            "set-plan needs a plan id, or --clear to serve every model again".to_owned(),
        ));
    }
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, provider_id)?;
    let plan_id = plan.map(str::trim).filter(|p| !p.is_empty());
    if let Some(plan_id) = plan_id {
        if !p
            .model_plans
            .iter()
            .any(|candidate| candidate.id == plan_id)
        {
            let known: Vec<&str> = p.model_plans.iter().map(|c| c.id.as_str()).collect();
            let mut e = CliError::validation(format!(
                "provider `{provider_id}` has no model plan `{plan_id}`"
            ));
            if known.is_empty() {
                e = e.with_detail(format!(
                    "define one with `mr provider plan {provider_id} {plan_id} --allow <models>`"
                ));
            } else {
                e = e.with_detail(format!("known plans: {}", known.join(", ")));
            }
            return Err(e);
        }
    }
    let a = find_account_mut(p, account_key)?;
    let label = a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned());
    let before = a.model_plan.clone();
    a.model_plan = plan_id.map(str::to_owned);
    let after = a.model_plan.clone();
    let out = ctx.save(&cfg)?;
    let human = match (&before, &after) {
        (Some(_), None) => format!(
            "account `{label}` on `{provider_id}` now serves every model the provider lists"
        ),
        (_, Some(plan_id)) => {
            format!("account `{label}` on `{provider_id}` now serves plan `{plan_id}`")
        }
        (None, None) => format!("account `{label}` on `{provider_id}` was already ungated"),
    };
    ctx.finish(
        &out,
        vec![human],
        serde_json::json!({ "provider": provider_id, "account": label, "plan": after }),
    )
}

fn check_credit_usd(usd: f64) -> Result<(), CliError> {
    if !usd.is_finite() || usd < 0.0 {
        return Err(CliError::validation(
            "--credit-usd must be a finite, non-negative dollar amount".to_owned(),
        )
        .with_detail("for example `--credit-usd 25` or `--credit-usd 12.50`"));
    }
    Ok(())
}

fn set_credit(
    ctx: &Ctx,
    provider_id: &str,
    account_key: &str,
    usd: Option<f64>,
    clear: bool,
) -> Result<(), CliError> {
    if usd.is_none() && !clear {
        return Err(CliError::usage(
            "set-credit needs --usd <amount>, or --clear to forget a declared balance".to_owned(),
        ));
    }
    if let Some(usd) = usd {
        check_credit_usd(usd)?;
    }
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, provider_id)?;
    let a = find_account_mut(p, account_key)?;
    let label = a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned());
    a.credit_usd = usd;
    let out = ctx.save(&cfg)?;
    let human = match usd {
        Some(usd) => {
            format!("account `{label}` on `{provider_id}` declares a ${usd:.2} credit balance")
        }
        None => format!("account `{label}` on `{provider_id}` no longer declares a credit balance"),
    };
    ctx.finish(
        &out,
        vec![human],
        serde_json::json!({ "provider": provider_id, "account": label, "credit_usd": usd }),
    )
}

fn edit_tags(
    ctx: &Ctx,
    provider_id: &str,
    account_key: &str,
    tags: &[String],
    add: bool,
) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let p = require_provider_mut(&mut cfg, provider_id)?;
    let a = find_account_mut(p, account_key)?;
    let label = a.label.clone().unwrap_or_else(|| a.id.as_str().to_owned());
    let mut changed = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            return Err(CliError::validation("a tag cannot be empty"));
        }
        if add {
            if !a.has_tag(tag) {
                a.tags.push(tag.to_owned());
                changed.push(tag.to_owned());
            }
        } else if let Some(index) = a.tags.iter().position(|t| t.eq_ignore_ascii_case(tag)) {
            a.tags.remove(index);
            changed.push(tag.to_owned());
        }
    }
    let remaining = a.tags.clone();
    let out = ctx.save(&cfg)?;
    let human = if changed.is_empty() {
        vec![format!(
            "account `{label}` on `{provider_id}` already has {}",
            if add {
                "those tags"
            } else {
                "none of those tags"
            }
        )]
    } else {
        vec![
            format!(
                "account `{label}` on `{provider_id}` {} {}",
                if add { "tagged" } else { "untagged" },
                changed.join(", ")
            ),
            if remaining.is_empty() {
                "the account now has no tags".to_owned()
            } else {
                format!("tags: {}", remaining.join(", "))
            },
        ]
    };
    ctx.finish(
        &out,
        human,
        serde_json::json!({
            "provider": provider_id,
            "account": label,
            "tags": remaining,
            "changed": changed,
        }),
    )
}
