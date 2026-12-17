//! `mr person` — the people whose machines accounts egress through.
//!
//! A person is a tag plus a proxy. Tagging an account with that tag is the whole configuration:
//! the account's traffic then leaves through that person's proxy, and a combo step can select the
//! account by the same tag. Nothing here stores a credential — the proxy's own secret lives in the
//! vault under the proxy's `secret_ref`, exactly as it does for a proxy configured by hand.

use clap::Subcommand;

use mr_core::config::PersonConfig;

use crate::output::{print_json, say, CliError, Table};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum PersonCmd {
    /// Declare a person: a tag, and the proxy their accounts should egress through.
    Add(AddArgs),
    /// List the declared people.
    List,
    /// Remove a person. Accounts keep their tag; they simply stop being routed through it.
    Remove {
        /// The person's tag.
        tag: String,
    },
}

#[derive(clap::Args, Debug)]
pub struct AddArgs {
    /// The tag that names this person, for example `alice`.
    pub tag: String,
    /// The proxy id their accounts should use, for example a Tailscale peer's SOCKS5 endpoint.
    #[arg(long)]
    pub proxy: String,
    /// A human-readable name, shown instead of the tag where there is room.
    #[arg(long)]
    pub label: Option<String>,
}

/// Run a person subcommand.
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
    // The proxy has to exist: a person pointing at a proxy id that is not configured would send
    // their accounts out directly, which is the opposite of what the operator asked for. The
    // request path tolerates it (a missing proxy is a direct connection), but a *new* declaration
    // that cannot work is worth refusing while the operator is still looking at it.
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
        // Nothing to write, so nothing is saved: a no-op must not rewrite the config and bump the
        // routing digest, which would make every relay reload for no reason.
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
        // Counting the accounts that resolve to this person is the useful number: it is what the
        // operator is about to route, and it is the only way to notice a tag that matches nothing.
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
    // Accounts keep the tag: it is a note about who the account belongs to, and it stays true after
    // the person stops being routed. Only the egress changes, and it changes to a direct
    // connection, which is what the request path does for a tag that names nobody.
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
