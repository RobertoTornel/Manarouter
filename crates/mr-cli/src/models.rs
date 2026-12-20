//! `mr models` — a provider's model catalogue: read it from config, refresh it from upstream.
//!
//! `models sync` is one bounded `GET /models` per provider, merged with the rule mr-core itself
//! establishes: `manual` entries are authoritative and a sync never overwrites them.

use clap::Subcommand;
use std::collections::{HashMap, HashSet};

use mr_core::dialect::{AuthKind, ReasoningLevel};
use mr_core::ids::Millis;
use mr_core::model::{ModelEntry, ModelSource, Provider};

use crate::output::{all_labels, parse_choice, print_json, require_provider, say, CliError, Table};
use crate::provider::net;
use crate::provider::{auth_headers, credential};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum ModelsCmd {
    /// List models (`models list` alone lists every provider's, as qualified ids).
    List {
        /// Provider id (positional).
        provider: Option<String>,
        /// Provider id (`--provider`, the same value as the positional).
        #[arg(long = "provider")]
        provider_flag: Option<String>,
        /// Only entries with this source: synced, manual, inferred.
        #[arg(long, value_name = "SOURCE")]
        source: Option<String>,
    },
    /// Fetch the provider's model list over the network and store it.
    Sync {
        /// Provider id (positional).
        provider: Option<String>,
        /// Sync every configured provider.
        #[arg(long)]
        all: bool,
    },
}

impl ModelsCmd {
    /// The provider a `List` invocation should operate on, from either spelling.
    pub fn list_provider<'a>(
        provider: &'a Option<String>,
        provider_flag: &'a Option<String>,
    ) -> Option<&'a str> {
        provider.as_deref().or(provider_flag.as_deref())
    }
}

/// Run a models subcommand.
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

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

/// `--source` accepts the serde spelling and the obvious colloquial aliases.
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

    // No provider: every stored model, qualified with its provider so the id is unambiguous.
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

// ---------------------------------------------------------------------------
// sync
// ---------------------------------------------------------------------------

/// One model as the upstream described it.
#[derive(Debug)]
struct Fetched {
    id: String,
    pricing: Option<mr_core::model::PricingPlan>,
    /// Canonical `-<level>` suffixes folded from separate provider ids, when present.
    reasoning_levels: Vec<ReasoningLevel>,
    label: Option<String>,
    context_length: Option<u32>,
    max_output_tokens: Option<u32>,
    capabilities: Vec<mr_core::dialect::Capability>,
}

/// Parse a `/models` reply: OpenAI's `{"data":[{"id":...}]}`, Google's
/// `{"models":[{"name":"models/...",...}]}`, or a bare array. The Google `models/` prefix is
/// stripped — the relay's `model` field carries the bare id and the endpoint re-adds it. Canonical
/// reasoning-level suffixes are folded into the base model only when that base is also reported
/// **and** the provider's dialect can send the level; otherwise an id such as `foo-max` remains a
/// real model in its own right.
///
/// The dialect check is what stops a sync from writing a level the validator would refuse. An
/// OpenAI-shaped provider that lists `foo` and `foo-max` is telling us it has two model ids, not
/// that it can send `reasoning_effort: "max"`; folding the suffix would invent a tier the dialect
/// lowers to `xhigh`.
fn parse_models(body: &str, dialect: mr_core::dialect::Dialect) -> Result<Vec<Fetched>, CliError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| CliError::failure(format!("the /models response is not JSON: {e}")))?;
    let arr = if let Some(a) = v.as_array() {
        a
    } else {
        v.get("data")
            // Cloudflare serves its model list from the platform search endpoint, whose
            // array sits under `result`; accepting it keeps one reader for every list shape
            // the shipped providers actually serve.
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

    // Decide against the complete id set, not only ids seen so far, so suffix-first provider lists
    // fold identically to base-first lists. A base that is absent keeps the suffixed id intact, and
    // so does a level this provider's dialect cannot put on the wire.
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

/// Split an id only when it ends in one of the canonical level spellings and has a non-empty base.
///
/// `ReasoningLevel::parse` accepts human-friendly aliases (`x-high`, `extra-high`) that are useful
/// in config but are not canonical provider id tokens; this helper deliberately uses the canonical
/// eight-token vocabulary — the same list as `LEVEL_SUFFIXES` in `mr-core` — instead.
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

/// Merge a fetch into a provider's catalogue. Returns `(added, refreshed)`.
///
/// The rule mirrors [`mr_core::model::ModelSource::is_overwritable_by_sync`]: a `manual` entry
/// keeps every field the operator typed; only `synced_at` moves.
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
    // Credential is optional here: plenty of local providers (`ollama`, `vllm`) expose /models
    // without auth. If one exists we attach it; if not we still ask.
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
    let mut query = String::new();
    if let Some(secret) = &secret {
        match &p.auth {
            AuthKind::QueryParam { param } => {
                query = format!("?{}={}", net::url_encode(param), net::url_encode(secret));
            }
            _ => headers = auth_headers(p, secret)?,
        }
    }
    // A base URL may name a per-account placeholder (cloudflare-ai addresses
    // .../accounts/{account_id}/...), and the account supplies the value. Filling it here
    // mirrors the relay's request-path substitution: a sync that dials the raw template
    // would ask Cloudflare to route to the literal path %7Baccount_id%7D and report the
    // provider as broken when only the sync was. The first enabled account's values fill
    // the template, which is the same account a one-account provider syncs as.
    let base = {
        let account = p
            .accounts
            .iter()
            .find(|a| a.enabled && !a.placeholders.is_empty())
            .or_else(|| p.accounts.first());
        let template = p.base_url.trim_end_matches('/');
        match account {
            Some(a) => match mr_core::placeholders::substitute(template, &a.placeholders) {
                Ok(filled) => filled,
                Err(problem) => {
                    return Err(CliError::failure(problem.message()));
                }
            },
            None => template.to_owned(),
        }
    };
    // An operator override for the models route wins, exactly as it does on the relay's
    // request path: a provider whose list endpoint is not /models under the base URL
    // (Cloudflare lists at /ai/models/search) says so in route_overrides, and a sync that
    // ignored it would report the provider broken when only the path was wrong.
    let models_path = p
        .route_overrides
        .get(mr_core::dialect::RouteKind::Models.as_config_key())
        .map(|path| path.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| "models".to_owned());
    let url = if let Some(tokens) = freecode_tokens {
        let url = mr_core::oauth::freecode::MODELS_URL.to_owned();
        headers = mr_core::oauth::freecode::request_headers(&tokens, "GET", &url)
            .map_err(|_| CliError::failure("Freecode request signing failed"))?
            .into_iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        headers.push(("x-freecode-ember-fallback-v1".into(), "1".into()));
        if let Some(platform) = mr_core::oauth::platform("freecode") {
            headers.extend(
                platform
                    .fingerprint_headers()
                    .iter()
                    .map(|(name, value)| ((*name).into(), (*value).into())),
            );
        }
        url
    } else {
        format!("{base}/{models_path}{query}")
    };
    let pid = p.id.as_str().to_owned();

    let reply = net::request_bounded(
        client,
        http::Method::GET,
        &url,
        &headers,
        None,
        std::time::Duration::from_secs(20),
        // A catalogue is data, not a probe: infron answers with 513 models, and the probe-sized cap
        // cut that reply at 16 KiB mid-string, which surfaced as "the /models response is not JSON"
        // — a parse error naming the symptom and hiding the truncation.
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
        match sync_one(ctx, &client, &mut cfg, i).await {
            Ok(s) => summaries.push(s),
            Err(e) => {
                if !all {
                    // Single target: its failure is the command's failure, and nothing changed.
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
