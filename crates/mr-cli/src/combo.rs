//! `mr combo` — named model routes, and the ordered steps inside them.
//!
//! The operator's step order is authoritative ([`mr_core::model::Combo`'s own docs say so]):
//! this module never sorts steps, and `combo step move` is the only way to reorder them.
//! Bounds problems on step indices are usage errors (the operator is pointing at a place that
//! does not exist in the command itself); removing the last step is refused as a validation
//! problem, because a combo with no routable steps cannot compile into a snapshot.

use clap::Subcommand;

use mr_core::config::Config;
use mr_core::dialect::{ComboStrategy, MidstreamPolicy};
use mr_core::model::{Combo, ComboStep};

use crate::output::{
    all_labels, parse_choice, print_json, require_combo, require_provider, say, warn, CliError,
    Table,
};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum ComboCmd {
    /// Add a combo (`combo create` is an alias; the name can be positional or --name).
    #[command(alias = "create")]
    Add(AddArgs),
    /// List combos: names, ids, strategies, step counts.
    List,
    /// Show one combo with its numbered steps.
    Show {
        /// Combo name or id.
        name: String,
    },
    /// Remove a combo.
    Remove {
        /// Combo name or id.
        name: String,
        /// Required when client keys or aliases reference this combo by name.
        #[arg(long)]
        force: bool,
    },
    /// Re-enable a disabled combo.
    Enable {
        /// Combo name or id.
        name: String,
    },
    /// Disable a combo without deleting it.
    Disable {
        /// Combo name or id.
        name: String,
    },
    /// Edit a combo's steps: add, remove or move them.
    #[command(subcommand)]
    Step(StepCmd),
}

#[derive(clap::Args, Debug)]
pub struct AddArgs {
    /// Combo name (positional). `--name` says the same thing.
    #[arg(value_name = "NAME", required_unless_present = "name")]
    pub positional: Option<String>,
    /// Combo name, when you prefer a flag to the positional.
    #[arg(long)]
    pub name: Option<String>,
    /// Add a step, `provider/model` (repeat to build a chain).
    #[arg(long = "step", value_name = "PROVIDER/MODEL")]
    pub step: Vec<String>,
    /// Selection strategy: priority, round-robin,
    /// reset-aware-priority (default: priority).
    #[arg(long = "strategy", value_name = "STRATEGY")]
    pub strategy: Option<String>,
    /// What to do once bytes are on the wire: restart, resume,
    /// terminate (default: restart).
    #[arg(long = "midstream-policy", value_name = "POLICY")]
    pub midstream_policy: Option<String>,
    /// Hide the combo from model listings.
    #[arg(long)]
    pub hidden: bool,
    /// Race the first steps and take the fastest good answer.
    #[arg(long)]
    pub hedge: bool,
    /// Comma-separated step indices that race (with --hedge).
    #[arg(long, value_name = "0,1,2")]
    pub participants: Option<String>,
    /// Hedging eligibility window in milliseconds (with --hedge).
    #[arg(long, value_name = "MS")]
    pub window_ms: Option<u64>,
    /// Which accounts the steps may use: an account id, or a tag (bare or `tag:<name>`).
    ///
    /// Applies to every step of the new combo, so it is only useful when the steps share a
    /// provider. Omit it to let every account serve, which is the default. Use
    /// `mr combo step accounts` to set one step's selection afterwards.
    #[arg(long = "accounts", value_name = "SELECTOR", value_delimiter = ',')]
    pub accounts: Vec<String>,
}

impl AddArgs {
    /// The combo name from whichever spelling was used. clap guarantees at least one is present
    /// (`positional` is `required_unless_present = "name"`).
    pub fn resolved_name(&self) -> Option<&str> {
        self.positional.as_deref().or(self.name.as_deref())
    }
}

#[derive(Subcommand, Debug)]
pub enum StepCmd {
    /// Append (or insert with --at) one `provider/model` step.
    Add {
        /// Combo name or id.
        name: String,
        /// The step, `provider/model`.
        #[arg(long = "step", value_name = "PROVIDER/MODEL")]
        step: String,
        /// Insert position instead of appending (0-based).
        #[arg(long, value_name = "INDEX")]
        at: Option<usize>,
        /// Which accounts this step may use: an account id, or a tag (bare or `tag:<name>`).
        #[arg(long = "accounts", value_name = "SELECTOR", value_delimiter = ',')]
        accounts: Vec<String>,
    },
    /// Choose which accounts one step may use (replaces the current selection).
    Accounts {
        /// Combo name or id.
        name: String,
        /// Step index, as printed by `combo show`.
        index: usize,
        /// Account ids or tags. Omit with --all to let every account serve again.
        #[arg(long = "accounts", value_name = "SELECTOR", value_delimiter = ',')]
        accounts: Vec<String>,
        /// Clear the selection, so every account of the step's provider may serve.
        #[arg(long, conflicts_with = "accounts")]
        all: bool,
    },
    /// Delete one step by index.
    Remove {
        /// Combo name or id.
        name: String,
        /// Step index, as printed by `combo show`.
        index: usize,
    },
    /// Move one step from index `from` to index `to` (`combo step move <name> <from> <to>`).
    Move {
        /// Combo name or id.
        name: String,
        /// Step index to move.
        from: usize,
        /// Index to move it to.
        to: usize,
    },
}

/// `MidstreamPolicy` has no `ALL` const; held honest by `midstream_choices_match_serde`.
const MIDSTREAM_CHOICES: [&str; 2] = ["restart", "terminate"];

/// Run a combo subcommand.
pub async fn run(cmd: ComboCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        ComboCmd::Add(a) => add(ctx, a),
        ComboCmd::List => list(ctx),
        ComboCmd::Show { name } => show(ctx, &name),
        ComboCmd::Remove { name, force } => remove(ctx, &name, force),
        ComboCmd::Enable { name } => set_enabled(ctx, &name, true),
        ComboCmd::Disable { name } => set_enabled(ctx, &name, false),
        ComboCmd::Step(step) => step_cmd(ctx, step),
    }
}

// ---------------------------------------------------------------------------
// steps
// ---------------------------------------------------------------------------

/// Split `provider/model` on the first slash only: model ids legitimately contain slashes
/// (`accounts/.../models/...` on Google-style endpoints).
fn parse_step(spec: &str) -> Result<(String, String), CliError> {
    let (provider, model) = spec.split_once('/').ok_or_else(|| {
        CliError::usage(format!(
            "--step expects `provider/model`, got `{spec}` (no `/`)"
        ))
    })?;
    let (provider, model) = (provider.trim(), model.trim());
    if provider.is_empty() || model.is_empty() {
        return Err(CliError::usage(format!(
            "--step expects `provider/model`, got `{spec}`"
        )));
    }
    Ok((provider.to_owned(), model.to_owned()))
}

/// Parse a step against the current config: the provider must exist, or the combo would compile
/// to a step that can never run (mr-core reports that as `unknown provider` much later).
fn build_step(cfg: &Config, spec: &str) -> Result<ComboStep, CliError> {
    let (provider, model) = parse_step(spec)?;
    let p = require_provider(cfg, &provider)?;
    if !p.enabled {
        warn(format!(
            "provider `{provider}` is disabled; the step will not be routable until it is enabled"
        ));
    }
    Ok(ComboStep::new(&provider, &model))
}

/// `--participants 0,1,2` — explicit step indices, in priority order.
fn parse_participants(raw: &str, steps: usize) -> Result<Vec<u16>, CliError> {
    let mut out: Vec<u16> = Vec::new();
    for piece in raw.split(',') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let n: u16 = piece.parse().map_err(|_| {
            CliError::usage(format!(
                "--participants expects comma-separated step indices, got `{raw}`"
            ))
        })?;
        if n as usize >= steps {
            return Err(CliError::validation(format!(
                "participant index {n} is out of range: the combo has {steps} step(s), \
                 so the valid indices are 0..{}",
                steps.saturating_sub(1)
            )));
        }
        if out.contains(&n) {
            return Err(CliError::usage(format!(
                "participant index {n} appears twice"
            )));
        }
        out.push(n);
    }
    if out.is_empty() {
        return Err(CliError::usage(
            "--participants needs at least one step index, for example --participants 0,1",
        ));
    }
    Ok(out)
}

/// Position of a combo by name or id, with `require_combo`'s not-found error.
fn combo_position(cfg: &Config, name: &str) -> Result<usize, CliError> {
    require_combo(cfg, name)?;
    cfg.combos
        .iter()
        .position(|c| c.name == name || c.id.as_str() == name)
        .ok_or_else(|| CliError::not_found(format!("no combo named `{name}`")))
}

// ---------------------------------------------------------------------------
// add / list / show / remove / enable / disable
// ---------------------------------------------------------------------------

fn add(ctx: &Ctx, args: AddArgs) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;

    // Two spellings, one opinion: if both are given they must agree, then `resolved_name`
    // (positional first, --name as fallback) is the name.
    let name: String = match (args.positional.as_deref(), args.name.as_deref()) {
        (Some(p), Some(n)) if p != n => {
            return Err(CliError::usage(format!(
                "combo name given twice and differently: `{p}` and `{n}`"
            )));
        }
        _ => args
            .resolved_name()
            .ok_or_else(|| {
                CliError::usage("a combo needs a name: `mr combo add <name> --step provider/model`")
            })?
            .to_owned(),
    };
    if name.is_empty() {
        return Err(CliError::usage("a combo name cannot be empty"));
    }
    if cfg.combo(&name).is_some() {
        return Err(CliError::validation(format!(
            "combo `{name}` already exists; nothing was written"
        ))
        .with_detail(format!("inspect it with `mr combo show {name}`")));
    }
    if args.step.is_empty() {
        return Err(CliError::usage(format!(
            "combo `{name}` needs at least one --step provider/model"
        ))
        .with_detail("for example: --step openai/gpt-5.5 --step anthropic/claude-sonnet-4-5"));
    }

    // Build every step first: one unknown provider means nothing is written at all.
    let mut specs = Vec::with_capacity(args.step.len());
    for spec in &args.step {
        specs.push(build_step(&cfg, spec)?);
    }

    let first = specs.remove(0);
    let mut combo = Combo::new(&name, first);
    combo.steps.extend(specs); // flag order, preserved exactly
    if !args.accounts.is_empty() {
        for step in &mut combo.steps {
            step.accounts = args.accounts.clone();
        }
    }

    if let Some(strategy) = &args.strategy {
        combo.strategy = parse_choice(
            "--strategy",
            strategy,
            &all_labels(&ComboStrategy::ALL),
            ComboStrategy::parse,
        )?;
    }
    if let Some(policy) = &args.midstream_policy {
        combo.midstream_policy = parse_choice(
            "--midstream-policy",
            policy,
            &MIDSTREAM_CHOICES.map(str::to_owned),
            MidstreamPolicy::parse,
        )?;
    }
    if args.hidden {
        combo.hidden = true;
    }
    if args.hedge {
        combo.hedge.enabled = true;
    }
    if let Some(raw) = &args.participants {
        combo.hedge.participants = parse_participants(raw, combo.steps.len())?;
        combo.hedge.enabled = true; // naming participants is asking for the race
    }
    if let Some(ms) = args.window_ms {
        combo.hedge.window_ms = u16::try_from(ms).map_err(|_| {
            CliError::validation(format!(
                "--window-ms must fit in a u16 (max 65535); got {ms}"
            ))
        })?;
        combo.hedge.enabled = true;
    }

    let human = vec![
        format!("combo `{name}` added with {} step(s)", combo.steps.len()),
        format!("steps: {}", args.step.join("  ")),
        format!("next: mr key create --allow-models \"{name}\""),
    ];
    let doc = serde_json::to_value(&combo)
        .map_err(|e| CliError::failure(format!("cannot serialise the combo: {e}")))?;
    cfg.combos.push(combo);
    let out = ctx.save(&cfg)?;
    ctx.finish(&out, human, doc)
}

fn list(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    if ctx.json {
        return print_json(&cfg.combos);
    }
    let mut t = Table::new(["NAME", "ID", "STRATEGY", "STEPS", "ENABLED", "STATUS"]);
    for c in &cfg.combos {
        let enabled_steps = c.steps.iter().filter(|s| s.enabled).count();
        let status = if !c.enabled {
            "disabled"
        } else if enabled_steps == 0 {
            "no enabled steps"
        } else {
            "ready"
        };
        t.row(vec![
            c.name.clone(),
            c.id.as_str().to_owned(),
            serde_label_of(&c.strategy),
            format!("{} ({enabled_steps} on)", c.steps.len()),
            if c.enabled { "yes" } else { "no" }.to_owned(),
            status.to_owned(),
        ]);
    }
    t.print();
    if cfg.combos.is_empty() {
        say("no combos yet; `mr combo add <name> --step provider/model` creates one");
    }
    Ok(())
}

/// Serde label without importing `serde_label`'s whole vocabulary into this module's head.
fn serde_label_of<T: serde::Serialize>(v: &T) -> String {
    crate::output::serde_label(v)
}

fn show(ctx: &Ctx, name: &str) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let c = require_combo(&cfg, name)?;
    if ctx.json {
        return print_json(c);
    }
    let mut t = Table::new(["FIELD", "VALUE"]);
    t.row(vec!["name".to_owned(), c.name.clone()]);
    t.row(vec!["id".to_owned(), c.id.as_str().to_owned()]);
    t.row(vec!["strategy".to_owned(), serde_label_of(&c.strategy)]);
    t.row(vec![
        "midstream".to_owned(),
        serde_label_of(&c.midstream_policy),
    ]);
    t.row(vec![
        "enabled".to_owned(),
        if c.enabled { "yes" } else { "no" }.to_owned(),
    ]);
    t.row(vec![
        "hidden".to_owned(),
        if c.hidden { "yes" } else { "no" }.to_owned(),
    ]);
    t.row(vec![
        "hedge".to_owned(),
        if c.hedge.enabled {
            format!(
                "on (window {}ms{})",
                c.hedge.window_ms,
                if c.hedge.participants.is_empty() {
                    String::new()
                } else {
                    format!(", participants {:?}", c.hedge.participants)
                }
            )
        } else {
            "off".to_owned()
        },
    ]);
    t.print();

    let mut s = Table::new(["#", "PROVIDER", "MODEL", "WEIGHT", "ON", "ACCOUNTS", "NOTE"]);
    for (i, step) in c.steps.iter().enumerate() {
        s.row(vec![
            i.to_string(),
            step.provider.as_str().to_owned(),
            step.model.clone(),
            step.weight.to_string(),
            if step.enabled { "yes" } else { "no" }.to_owned(),
            // "all" is the default and the common case; spelling it out is what makes a
            // restricted step visible at a glance.
            if step.accounts.is_empty() {
                "all".to_owned()
            } else {
                step.accounts.join(",")
            },
            step.note.clone().unwrap_or_default(),
        ]);
    }
    s.print();
    Ok(())
}

/// Does an alias address this combo (`Brains` or `Brains/fast`)?
fn alias_points_to(alias_to: &str, combo: &str) -> bool {
    alias_to == combo || alias_to.starts_with(&format!("{combo}/"))
}

fn remove(ctx: &Ctx, name: &str, force: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let resolved = require_combo(&cfg, name)?;
    // Match references and delete by the resolved name: `name` may be the combo id,
    // so scanning with the raw token would miss aliases/keys that use the name (and
    // would let `remove <id>` bypass `--force`).
    let canonical_name: String = resolved.name.clone();
    let name: &str = canonical_name.as_str();

    let mut refs: Vec<String> = Vec::new();
    for a in &cfg.aliases {
        if alias_points_to(&a.to, name) {
            refs.push(format!("alias `{}` -> `{}`", a.from, a.to));
        }
    }
    for k in &cfg.client_keys {
        if k.allow_models.iter().any(|m| m == name) {
            refs.push(format!("client key `{}` allows model `{name}`", k.label));
        }
    }
    if !refs.is_empty() && !force {
        return Err(CliError::validation(format!(
            "combo `{name}` is still referenced; nothing was written"
        ))
        .with_details(refs)
        .with_detail("re-run with --force to remove it and those references"));
    }

    let aliases_dropped = cfg.aliases.len();
    cfg.aliases.retain(|a| !alias_points_to(&a.to, name));
    let aliases_dropped = aliases_dropped - cfg.aliases.len();
    let mut keys_touched = 0usize;
    for k in &mut cfg.client_keys {
        let before = k.allow_models.len();
        k.allow_models.retain(|m| m != name);
        if k.allow_models.len() != before {
            keys_touched += 1;
        }
    }
    cfg.combos
        .retain(|c| c.name != name && c.id.as_str() != name);

    let mut human = vec![format!("combo `{name}` removed")];
    if aliases_dropped > 0 {
        human.push(format!("{aliases_dropped} alias(es) dropped with it"));
    }
    if keys_touched > 0 {
        human.push(format!("{keys_touched} client key(s) updated"));
    }
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        human,
        serde_json::json!({
            "name": name,
            "removed": true,
            "aliases_dropped": aliases_dropped,
            "keys_updated": keys_touched,
        }),
    )
}

fn set_enabled(ctx: &Ctx, name: &str, enabled: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let idx = combo_position(&cfg, name)?;
    let c = &mut cfg.combos[idx];
    c.enabled = enabled;
    let name = c.name.clone();
    let verb = if enabled { "enabled" } else { "disabled" };
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![format!("combo `{name}` {verb}")],
        serde_json::json!({ "name": name, "enabled": enabled }),
    )
}

// ---------------------------------------------------------------------------
// combo step add / remove / move
// ---------------------------------------------------------------------------

fn step_cmd(ctx: &Ctx, cmd: StepCmd) -> Result<(), CliError> {
    match cmd {
        StepCmd::Add {
            name,
            step,
            at,
            accounts,
        } => step_add(ctx, &name, &step, at, &accounts),
        StepCmd::Accounts {
            name,
            index,
            accounts,
            all,
        } => step_accounts(ctx, &name, index, &accounts, all),
        StepCmd::Remove { name, index } => step_remove(ctx, &name, index),
        StepCmd::Move { name, from, to } => step_move(ctx, &name, from, to),
    }
}

fn step_add(
    ctx: &Ctx,
    name: &str,
    spec: &str,
    at: Option<usize>,
    accounts: &[String],
) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    // Validate the new step (provider must exist) before touching the combo.
    let mut step = build_step(&cfg, spec)?;
    step.accounts = accounts.to_vec();
    let idx = combo_position(&cfg, name)?;
    let combo = &mut cfg.combos[idx];
    let len = combo.steps.len();
    let insert_at = match at {
        Some(i) if i > len => {
            return Err(CliError::usage(format!(
                "insert position {i} is out of range: combo `{}` has {len} step(s), so positions \
                 are 0..={len}",
                combo.name
            )));
        }
        Some(i) => i,
        None => len,
    };
    combo.steps.insert(insert_at, step.clone());
    let combo_name = combo.name.clone();
    let human = vec![format!(
        "step inserted at {insert_at} of `{combo_name}`: {}/{}",
        step.provider.as_str(),
        step.model
    )];
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        human,
        serde_json::json!({
            "name": combo_name,
            "index": insert_at,
            "step": step,
        }),
    )
}

/// Replace one step's account selection.
///
/// The selectors are checked against the step's own provider here, so a typo is reported against
/// the flag that caused it rather than as a configuration problem from `save`. `Config::validate`
/// checks the same thing again — this is the friendlier of the two messages, not a second rule.
fn step_accounts(
    ctx: &Ctx,
    name: &str,
    index: usize,
    accounts: &[String],
    all: bool,
) -> Result<(), CliError> {
    if accounts.is_empty() && !all {
        return Err(CliError::usage(
            "step accounts needs --accounts <selector>, or --all to let every account serve",
        ));
    }
    let mut cfg = ctx.load()?;
    let idx = combo_position(&cfg, name)?;
    let combo = &mut cfg.combos[idx];
    let len = combo.steps.len();
    if index >= len {
        return Err(CliError::usage(format!(
            "step index {index} is out of range: combo `{}` has {len} step(s), so the valid \
             indices are 0..{}",
            combo.name,
            len.saturating_sub(1)
        )));
    }
    let provider_id = combo.steps[index].provider.clone();
    let provider = require_provider(&cfg, provider_id.as_str())?;
    let mut selected = Vec::new();
    for selector in accounts {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(CliError::usage("an account selector cannot be empty"));
        }
        if !provider
            .accounts
            .iter()
            .any(|a| mr_core::model::account_selector_matches(selector, a))
        {
            let known: Vec<String> = provider
                .accounts
                .iter()
                .map(|a| match a.label.as_deref() {
                    Some(label) => format!("{label} ({})", a.id),
                    None => a.id.as_str().to_owned(),
                })
                .collect();
            let mut e = CliError::not_found(format!(
                "`{selector}` matches no account of provider `{provider_id}`"
            ));
            e = if known.is_empty() {
                e.with_detail(format!("`{provider_id}` has no accounts"))
            } else {
                e.with_detail(format!("accounts: {}", known.join(", ")))
            };
            return Err(
                e.with_detail("a selector is an account id, or a tag (bare or `tag:<name>`)")
            );
        }
        if !selected.iter().any(|s: &String| s == selector) {
            selected.push(selector.to_owned());
        }
    }
    let combo = &mut cfg.combos[idx];
    combo.steps[index].accounts = selected.clone();
    let combo_name = combo.name.clone();
    let step_desc = format!(
        "{}/{}",
        combo.steps[index].provider.as_str(),
        combo.steps[index].model
    );
    let out = ctx.save(&cfg)?;
    let human = if selected.is_empty() {
        vec![format!(
            "step {index} of `{combo_name}` ({step_desc}) may use every account again"
        )]
    } else {
        vec![
            format!(
                "step {index} of `{combo_name}` ({step_desc}) may use: {}",
                selected.join(", ")
            ),
            "accounts not named here are not tried for this step".to_owned(),
        ]
    };
    ctx.finish(
        &out,
        human,
        serde_json::json!({
            "name": combo_name,
            "index": index,
            "accounts": selected,
        }),
    )
}

fn step_remove(ctx: &Ctx, name: &str, index: usize) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let idx = combo_position(&cfg, name)?;
    let combo = &mut cfg.combos[idx];
    let len = combo.steps.len();
    if index >= len {
        return Err(CliError::usage(format!(
            "step index {index} is out of range: combo `{}` has {len} step(s), so the valid \
             indices are 0..{}",
            combo.name,
            len.saturating_sub(1)
        )));
    }
    if len == 1 {
        return Err(CliError::validation(format!(
            "combo `{}` would be left without any steps",
            combo.name
        ))
        .with_detail("a combo needs at least one step to compile into a route")
        .with_detail(format!(
            "remove the whole combo with `mr combo remove {name}`"
        )));
    }
    let removed = combo.steps.remove(index);
    let combo_name = combo.name.clone();
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![format!(
            "step {index} removed from `{combo_name}`: {}/{}",
            removed.provider.as_str(),
            removed.model
        )],
        serde_json::json!({ "name": combo_name, "removed_index": index, "step": removed }),
    )
}

fn step_move(ctx: &Ctx, name: &str, from: usize, to: usize) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let idx = combo_position(&cfg, name)?;
    let combo = &mut cfg.combos[idx];
    let len = combo.steps.len();
    if from >= len || to >= len {
        let valid = format!("0..{}", len.saturating_sub(1));
        let which = if from >= len { from } else { to };
        let flag = if from >= len { "from" } else { "to" };
        return Err(CliError::usage(format!(
            "{flag} index {which} is out of range: combo `{}` has {len} step(s), so the valid \
             indices are {valid}",
            combo.name
        )));
    }
    let step = combo.steps.remove(from);
    let moved_desc = format!("{}/{}", step.provider.as_str(), step.model);
    combo.steps.insert(to, step);
    let combo_name = combo.name.clone();
    let snapshot: Vec<String> = combo
        .steps
        .iter()
        .map(|s| format!("{}/{}", s.provider.as_str(), s.model))
        .collect();
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![
            format!("moved step {from} -> {to} in `{combo_name}`: {moved_desc}"),
            format!("order: {}", snapshot.join("  ")),
        ],
        serde_json::json!({
            "name": combo_name,
            "from": from,
            "to": to,
            "order": snapshot,
        }),
    )
}
