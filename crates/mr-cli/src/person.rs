use clap::Subcommand;

use mr_core::config::PersonConfig;

use crate::output::{print_json, say, CliError, Table};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum PersonCmd {
    #[command(
        about = "Declare a person: a tag, and the proxy their accounts should egress through."
    )]
    Add(AddArgs),
    #[command(about = "List the declared people.")]
    List,
    #[command(
        about = "Remove a person. Accounts keep their tag; they simply stop being routed through it."
    )]
    Remove {
        #[arg(help = "The person's tag.")]
        tag: String,
    },
}

#[derive(clap::Args, Debug)]
pub struct AddArgs {
    #[arg(help = "The tag that names this person, for example `alice`.")]
    pub tag: String,
    #[arg(
        long,
        help = "The proxy id their accounts should use, for example a Tailscale peer's SOCKS5 endpoint."
    )]
    pub proxy: String,
    #[arg(
        long,
        help = "A human-readable name, shown instead of the tag where there is room."
    )]
    pub label: Option<String>,
}

pub async fn run(cmd: PersonCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        PersonCmd::Add(a) => add(ctx, a),
        PersonCmd::List => list(ctx),
        PersonCmd::Remove { tag } => remove(ctx, &tag),
    }
}

fn add(ctx: &Ctx, args: AddArgs) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let tag = args.tag.trim().to_owned();
    if tag.is_empty() {
        return Err(CliError::validation("a person's tag cannot be empty"));
    }
    if cfg.proxy(&args.proxy).is_none() {
        let known: Vec<String> = cfg.proxies.iter().map(|p| p.id.clone()).collect();
        let mut e = CliError::not_found(format!("no proxy with id `{}`", args.proxy));
        e = if known.is_empty() {
            e.with_detail("no proxies are configured; add one with `mr config` or the panel first")
        } else {
            e.with_detail(format!("known proxies: {}", known.join(", ")))
        };
        return Err(e);
    }
    if let Some(existing) = cfg.person_for_tag(&tag) {
        if existing.proxy != args.proxy {
            return Err(CliError::validation(format!(
                "`{tag}` is already a person, using proxy `{}`; nothing was written",
                existing.proxy
            ))
            .with_detail("remove it first with `mr person remove <tag>` to change the proxy"));
        }
        if ctx.json {
            return print_json(&serde_json::json!({
                "tag": tag,
                "proxy": args.proxy,
                "changed": false,
            }));
        }
        say(format!(
            "`{tag}` already routes through `{}`; nothing changed",
            args.proxy
        ));
        return Ok(());
    }
    let mut person = PersonConfig::new(&tag, &args.proxy);
    person.label = args.label.clone();
    cfg.people.push(person);
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![
            format!("`{tag}` now egresses through proxy `{}`", args.proxy),
            format!("tag an account with `mr account tag <provider> <account> {tag}` to use it"),
        ],
        serde_json::json!({ "tag": tag, "proxy": args.proxy, "changed": true }),
    )
}

fn list(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    if ctx.json {
        return print_json(&cfg.people);
    }
    if cfg.people.is_empty() {
        say("no people are declared; `mr person add <tag> --proxy <id>` sends that person's accounts through their machine");
        return Ok(());
    }
    let mut t = Table::new(["TAG", "LABEL", "PROXY", "ACCOUNTS"]);
    for person in &cfg.people {
        let mut accounts = 0usize;
        for provider in &cfg.providers {
            for account in &provider.accounts {
                if cfg
                    .person_for_account(account)
                    .is_some_and(|p| p.tag.eq_ignore_ascii_case(&person.tag))
                {
                    accounts += 1;
                }
            }
        }
        t.row(vec![
            person.tag.clone(),
            person.label.clone().unwrap_or_default(),
            person.proxy.clone(),
            accounts.to_string(),
        ]);
    }
    t.print();
    Ok(())
}

fn remove(ctx: &Ctx, tag: &str) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let tag = tag.trim();
    let Some(index) = cfg
        .people
        .iter()
        .position(|p| p.tag.eq_ignore_ascii_case(tag))
    else {
        let known: Vec<String> = cfg.people.iter().map(|p| p.tag.clone()).collect();
        let mut e = CliError::not_found(format!("no person tagged `{tag}`"));
        e = if known.is_empty() {
            e.with_detail("no people are declared")
        } else {
            e.with_detail(format!("known people: {}", known.join(", ")))
        };
        return Err(e);
    };
    let removed = cfg.people.remove(index);
    let mut affected = Vec::new();
    for provider in &cfg.providers {
        for account in &provider.accounts {
            if account.has_tag(&removed.tag) {
                affected.push(format!("{}/{}", provider.id, account.id));
            }
        }
    }
    let out = ctx.save(&cfg)?;
    let mut human = vec![format!(
        "`{}` is no longer a person; their accounts connect directly",
        removed.tag
    )];
    if !affected.is_empty() {
        human.push(format!(
            "{} account(s) keep the tag: {}",
            affected.len(),
            affected.join(", ")
        ));
    }
    ctx.finish(
        &out,
        human,
        serde_json::json!({ "tag": removed.tag, "proxy": removed.proxy, "accounts": affected }),
    )
}
