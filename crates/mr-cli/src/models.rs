use std::collections::{HashMap, HashSet};

use clap::Subcommand;
use mr_core::dialect::{AuthKind, ReasoningLevel};
use mr_core::ids::Millis;
use mr_core::model::{ModelEntry, ModelSource, Provider};

use crate::output::{all_labels, parse_choice, print_json, require_provider, say, CliError, Table};
use crate::provider::{auth_headers, credential, net};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum ModelsCmd {
    #[command(about = "List models (models list alone lists every provider's, as qualified ids).")]
    List {
        #[arg(help = "Provider id (positional).")]
        provider: Option<String>,
        #[arg(long = "provider", help = "Provider id (--provider, same value as positional).")]
        provider_flag: Option<String>,
        #[arg(
            long,
            value_name = "SOURCE",
            help = "Only entries with this source: synced, manual, inferred."
        )]
        source: Option<String>,
    },
    #[command(about = "Fetch the provider's model list over the network and store it.")]
    Sync {
        #[arg(help = "Provider id (positional).")]
        provider: Option<String>,
        #[arg(long, help = "Sync every configured provider.")]
        all: bool,
    },
}

impl ModelsCmd {
    pub fn list_provider<'a>(
        provider: &'a Option<String>,
        provider_flag: &'a Option<String>,
    ) -> Option<&'a str> {
        provider.as_deref().or(provider_flag.as_deref())
    }
}

pub async fn run(cmd: ModelsCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        ModelsCmd::List {
            provider,
            provider_flag,
            source,
        } => list(
            ctx,
            ModelsCmd::list_provider(&provider, &provider_flag),
            &source,
        ),
        ModelsCmd::Sync { provider, all } => sync(ctx, provider.as_deref(), all).await,
    }
}

fn parse_source(raw: &str) -> Result<ModelSource, CliError> {
    let choices = all_labels(&[
        ModelSource::Synced,
        ModelSource::Manual,
        ModelSource::Inferred,
    ]);
    parse_choice("--source", raw, &choices, |s| {
        Some(match s.to_ascii_lowercase().as_str() {
            "synced" | "sync" | "discovered" => ModelSource::Synced,
            "manual" | "hand" => ModelSource::Manual,
            "inferred" => ModelSource::Inferred,
            _ => return None,
        })
    })
}

fn row_for(id: &str, m: &ModelEntry) -> Vec<String> {
    vec![
        id.to_owned(),
        m.id.clone(),
        m.label.clone().unwrap_or_default(),
        m.context_length.map(|n| n.to_string()).unwrap_or_default(),
        crate::output::serde_label(&m.source),
    ]
}

const HEADERS: [&str; 5] = ["PROVIDER", "MODEL", "LABEL", "CONTEXT", "SOURCE"];

fn list(ctx: &Ctx, provider: Option<&str>, source: &Option<String>) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let filter = match source {
        Some(raw) => Some(parse_source(raw)?),
        None => None,
    };
    let matches = |m: &ModelEntry| filter.is_none_or(|f| m.source == f);

    if let Some(pid) = provider {
        let p = require_provider(&cfg, pid)?;
        if ctx.json {
            let entries: Vec<&ModelEntry> = p.models.iter().filter(|m| matches(m)).collect();
            return print_json(&entries);
        }
        let mut t = Table::new(HEADERS);
        for m in p.models.iter().filter(|m| matches(m)) {
            t.row(row_for(p.id.as_str(), m));
        }
        t.print();
        if t.is_empty() {
            if p.models.is_empty() {
                say(format!(
                    "no models stored for `{pid}`; run `mr models sync {pid}` to fetch them"
                ));
            } else {
                say("no models match that --source filter");
            }
        }
        return Ok(());
    }

    if ctx.json {
        let rows: Vec<serde_json::Value> = cfg
            .providers
            .iter()
            .flat_map(|p| {
                p.models
                    .iter()
                    .filter(|m| matches(m))
                    .map(|m| serde_json::json!({ "provider": p.id, "model": m }))
            })
            .collect();
        return print_json(&rows);
    }
    let mut t = Table::new(HEADERS);
    for p in &cfg.providers {
        for m in p.models.iter().filter(|m| matches(m)) {
            t.row(row_for(p.id.as_str(), m));
        }
    }
    t.print();
    if t.is_empty() {
        say("no models stored anywhere; run `mr models sync --all` to fetch them");
    }
    Ok(())
}

#[derive(Debug)]
struct Fetched {
    id: String,
    pricing: Option<mr_core::model::PricingPlan>,
    reasoning_levels: Vec<ReasoningLevel>,
    label: Option<String>,
    context_length: Option<u32>,
    max_output_tokens: Option<u32>,
    capabilities: Vec<mr_core::dialect::Capability>,
}

fn parse_models(body: &str, dialect: mr_core::dialect::Dialect) -> Result<Vec<Fetched>, CliError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| CliError::failure(format!("the /models response is not JSON: {e}")))?;
    let arr = if let Some(a) = v.as_array() {
        a
    } else {
        v.get("data")
            .or_else(|| v.get("models"))
            .or_else(|| v.get("result"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                CliError::failure("the /models response has neither a `data` nor a `models` array")
            })?
    };

    let number = |item: &serde_json::Value, keys: &[&str]| -> Option<u32> {
        keys.iter()
            .find_map(|k| item.get(*k).and_then(serde_json::Value::as_u64))
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
    };

    let mut out: Vec<Fetched> = Vec::new();
    let mut ids = HashSet::new();
    for item in arr {
        let f = if let Some(s) = item.as_str() {
            Fetched {
                id: s.to_owned(),
                pricing: None,
                reasoning_levels: Vec::new(),
                label: None,
                context_length: None,
                max_output_tokens: None,
                capabilities: Vec::new(),
            }
        } else {
            let id = item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .or_else(|| item.get("name").and_then(serde_json::Value::as_str))
                .ok_or_else(|| {
                    CliError::failure("a model entry has neither an `id` nor a `name`")
                })?;
            let label = item
                .get("label")
                .or_else(|| item.get("displayName"))
                .or_else(|| item.get("display_name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let capabilities = item
                .get("capabilities")
                .and_then(serde_json::Value::as_array)
                .map(|caps| {
                    caps.iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter_map(mr_core::dialect::Capability::parse)
                        .collect()
                })
                .unwrap_or_default();
            Fetched {
                id: id.to_owned(),
                pricing: item
                    .get("pricing")
                    .and_then(mr_core::pricing::provider_price),
                reasoning_levels: Vec::new(),
                label,
                context_length: number(
                    item,
                    &[
                        "context_length",
                        "contextLength",
                        "context_window",
                        "contextWindow",
                    ],
                ),
                max_output_tokens: number(item, &["max_output_tokens", "maxOutputTokens"]),
                capabilities,
            }
        };
        let id = f.id.strip_prefix("models/").unwrap_or(&f.id).to_owned();
        if id.is_empty() {
            continue;
        }
        ids.insert(id.clone());
        out.push(Fetched { id, ..f });
    }

    let mut levels_by_base: HashMap<String, Vec<ReasoningLevel>> = HashMap::new();
    let mut retained = Vec::with_capacity(out.len());
    for fetched in out {
        if let Some((base, level)) = canonical_level_suffix(&fetched.id) {
            if ids.contains(base) && dialect.supports_reasoning_level(level) {
                levels_by_base
                    .entry(base.to_owned())
                    .or_default()
                    .push(level);
                continue;
            }
        }
        retained.push(fetched);
    }
    for fetched in &mut retained {
        if let Some(levels) = levels_by_base.get(&fetched.id) {
            for level in levels {
                if !fetched.reasoning_levels.contains(level) {
                    fetched.reasoning_levels.push(*level);
                }
            }
        }
    }
    Ok(retained)
}

fn canonical_level_suffix(id: &str) -> Option<(&str, ReasoningLevel)> {
    let (base, suffix) = id.rsplit_once('-')?;
    if base.is_empty() {
        return None;
    }
    let level = match suffix {
        "none" => ReasoningLevel::None,
        "minimal" => ReasoningLevel::Minimal,
        "low" => ReasoningLevel::Low,
        "medium" => ReasoningLevel::Medium,
        "high" => ReasoningLevel::High,
        "xhigh" => ReasoningLevel::XHigh,
        "ultra" => ReasoningLevel::Ultra,
        "max" => ReasoningLevel::Max,
        _ => return None,
    };
    Some((base, level))
}

fn merge(p: &mut Provider, fetched: Vec<Fetched>, now: Millis) -> (usize, usize) {
    let mut added = 0usize;
    let mut refreshed = 0usize;
    for f in fetched {
        match p.models.iter_mut().find(|m| m.id == f.id) {
            Some(existing) => {
                if existing.source.is_overwritable_by_sync() {
                    if f.label.is_some() {
                        existing.label = f.label;
                    }
                    if f.context_length.is_some() {
                        existing.context_length = f.context_length;
                    }
                    if f.max_output_tokens.is_some() {
                        existing.max_output_tokens = f.max_output_tokens;
                    }
                    if !f.capabilities.is_empty() {
                        existing.capabilities = f.capabilities;
                    }
                    if !f.reasoning_levels.is_empty() {
                        existing.reasoning_levels = f.reasoning_levels;
                    }
                }
                if let Some(price) = &f.pricing {
                    mr_core::pricing::apply(existing, price);
                } else if existing.pricing.is_none() {
                    mr_core::pricing::apply_reference_price(p.id.as_str(), existing);
                }
                existing.synced_at = Some(now);
                refreshed += 1;
            }
            None => {
                let mut model = ModelEntry {
                    id: f.id,
                    source: ModelSource::Synced,
                    label: f.label,
                    context_length: f.context_length,
                    max_output_tokens: f.max_output_tokens,
                    capabilities: f.capabilities,
                    input_modalities: Vec::new(),
                    reasoning_levels: f.reasoning_levels,
                    default_reasoning_level: None,
                    reasoning_wire: None,
                    input_price_per_mtok: None,
                    output_price_per_mtok: None,
                    pricing: None,
                    pricing_model: None,
                    request_overrides: None,
                    synced_at: Some(now),
                    hidden: false,
                };
                if let Some(price) = &f.pricing {
                    mr_core::pricing::apply(&mut model, price);
                } else {
                    mr_core::pricing::apply_reference_price(p.id.as_str(), &mut model);
                }
                p.models.push(model);
                added += 1;
            }
        }
    }
    (added, refreshed)
}

#[derive(Debug)]
struct Summary {
    provider: String,
    total: usize,
    added: usize,
    refreshed: usize,
}

async fn sync_one(
    ctx: &Ctx,
    client: &net::HttpClient,
    cfg: &mut mr_core::config::Config,
    index: usize,
) -> Result<Summary, CliError> {
    let now = Millis::now();
    let freecode = matches!(&cfg.providers[index].auth, AuthKind::OAuth { platform } if platform == "freecode");
    let freecode_tokens = if freecode {
        let account = cfg.providers[index]
            .accounts
            .iter()
            .find(|a| a.enabled && a.oauth_ref.is_some())
            .ok_or_else(|| CliError::failure("connect a Freecode account before syncing models"))?;
        let id = account.oauth_ref.as_ref().unwrap();
        let store = mr_core::store::Store::open(&mr_core::config::database_path())
            .map_err(CliError::from)?;
        let record = store
            .get_oauth_credential(id)
            .map_err(CliError::from)?
            .filter(|record| record.platform == "freecode")
            .ok_or_else(|| CliError::failure("Freecode account metadata is missing"))?;
        let platform = mr_core::oauth::platform("freecode")
            .ok_or_else(|| CliError::failure("Freecode OAuth is unavailable"))?;
        let store = std::sync::Arc::new(mr_core::oauth::refresh::VaultStore::new(ctx.vault()?));
        let refresher = mr_core::oauth::refresh::Refresher::new(platform, store);
        Some(
            refresher
                .ensure_fresh(&record.vault_ref, false)
                .await
                .map_err(|e| CliError::failure(e.message))?,
        )
    } else {
        None
    };
    let secret = if freecode {
        None
    } else {
        match credential(ctx, &cfg.providers[index]) {
            Ok(s) => Some(s),
            Err(e) if e.exit == crate::output::Exit::NotFound => None,
            Err(e) => return Err(e),
        }
    };
    let p = &mut cfg.providers[index];
    let mut headers = Vec::new();
    let base = {
        let account = p
            .accounts
            .iter()
            .find(|a| a.enabled && !a.placeholders.is_empty())
            .or_else(|| p.accounts.first());
        let template = p.base_url.trim_end_matches('/');
        match account {
            Some(a) => mr_core::placeholders::substitute(template, &a.placeholders)
                .map_err(|problem| CliError::failure(problem.message()))?,
            None => template.to_owned(),
        }
    };
    let models_path = p
        .route_overrides
        .get(mr_core::dialect::RouteKind::Models.as_config_key())
        .map(|path| path.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| "models".to_owned());
    let mut url = if let Some(tokens) = freecode_tokens {
        let (url, signed_headers) = mr_core::oauth::freecode::models_request(&tokens)
            .map_err(|_| CliError::failure("Freecode request signing failed"))?;
        headers = signed_headers;
        url
    } else {
        format!("{base}/{models_path}")
    };
    if let Some(secret) = &secret {
        match &p.auth {
            AuthKind::QueryParam { .. } => crate::provider::apply_query_credential(&mut url, p, secret),
            _ => headers = auth_headers(p, secret)?,
        }
    }
    let pid = p.id.as_str().to_owned();

    let reply = net::request_bounded(
        client,
        http::Method::GET,
        &url,
        &headers,
        None,
        std::time::Duration::from_secs(20),
        net::CATALOGUE_MAX_BODY,
    )
    .await?;
    if !reply.status.is_success() {
        let mut e = CliError::failure(format!(
            "`{pid}` GET /models returned HTTP {}",
            reply.status.as_u16()
        ));
        let body: String = crate::output::redact_text(&reply.body)
            .chars()
            .take(300)
            .collect();
        if !body.trim().is_empty() {
            e = e.with_detail(body);
        }
        if matches!(reply.status.as_u16(), 401 | 403) {
            e = e.with_detail(format!(
                "the credential was rejected; check it with `mr provider test {pid}` \
                 or add a fresh one: `mr account add {pid} --secret-stdin`"
            ));
        }
        return Err(e);
    }

    let fetched = parse_models(&reply.body, p.dialect)?;
    let (added, refreshed) = merge(p, fetched, now);
    p.models_synced_at = Some(now);
    Ok(Summary {
        provider: pid,
        total: p.models.len(),
        added,
        refreshed,
    })
}

async fn sync(ctx: &Ctx, provider: Option<&str>, all: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    if all && provider.is_some() {
        return Err(CliError::usage("give a provider id or --all, not both"));
    }
    let targets: Vec<usize> = if all {
        let idx: Vec<usize> = cfg
            .providers
            .iter()
            .enumerate()
            .filter(|(_, p)| p.enabled)
            .map(|(i, _)| i)
            .collect();
        if idx.is_empty() {
            if cfg.providers.is_empty() {
                return Err(CliError::not_found(
                    "no providers configured; add one with `mr provider add openai`",
                ));
            }
            return Err(CliError::not_found(
                "no enabled providers to sync; enable one with `mr provider enable <id>`",
            ));
        }
        idx
    } else {
        let pid = provider.ok_or_else(|| {
            CliError::usage("name a provider: `mr models sync openai`, or pass --all")
        })?;
        let i = cfg
            .providers
            .iter()
            .position(|p| p.id.as_str() == pid)
            .ok_or_else(|| CliError::not_found(format!("no provider with id `{pid}`")))?;
        vec![i]
    };

    let client = net::client();
    let mut summaries = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for i in targets {
        let pid = cfg.providers[i].id.as_str().to_owned();
        match sync_one(ctx, client, &mut cfg, i).await {
            Ok(s) => summaries.push(s),
            Err(e) => {
                if !all {
                    return Err(e);
                }
                failures.push(format!("{pid}: {}", e.message));
            }
        }
    }

    let mut human: Vec<String> = summaries
        .iter()
        .map(|s| {
            format!(
                "`{}`: {} models ({} added, {} refreshed)",
                s.provider, s.total, s.added, s.refreshed
            )
        })
        .collect();
    if all {
        for f in &failures {
            human.push(format!("FAILED {f}"));
        }
    }
    let skipped_disabled: Vec<String> = cfg
        .providers
        .iter()
        .filter(|p| !p.enabled)
        .map(|p| p.id.as_str().to_owned())
        .collect();
    if all && !skipped_disabled.is_empty() {
        human.push(format!(
            "skipped (disabled): {}",
            skipped_disabled.join(", ")
        ));
    }

    let doc = serde_json::json!({
        "synced": summaries
            .iter()
            .map(|s| serde_json::json!({
                "provider": s.provider,
                "models": s.total,
                "added": s.added,
                "refreshed": s.refreshed,
            }))
            .collect::<Vec<_>>(),
        "failed": failures,
    });
    let out = ctx.save(&cfg)?;
    ctx.finish(&out, human, doc)?;
    if !failures.is_empty() {
        return Err(CliError::failure(format!(
            "{} provider(s) failed to sync; the others were stored",
            failures.len()
        ))
        .with_details(failures));
    }
    Ok(())
}
