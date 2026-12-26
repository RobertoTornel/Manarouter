//! `mr key` — client keys the relay accepts from callers.
//!
//! The plaintext of a key exists for exactly one moment: the output of `key create`. It is hashed
//! (SHA-256, lowercase hex — the exact format the relay's `KeyEntry::from_config` verifies) into
//! config.json and never stored or printed again — `key list` shows id, label, prefix and
//! permissions only, and its `--json` output strips `key_hash` the way the panel API does.
//!
//! The mint format (`mr-` + 50 lowercase hex chars from 25 random bytes, prefix = the first seven
//! characters) mirrors `manarouter-conductor`'s `generate_client_key`, so a key minted by the CLI
//! and one minted by the panel are indistinguishable to the relay.

use clap::Subcommand;

use mr_core::config::Config;
use mr_core::dialect::RouteKind;
use mr_core::ids::ClientKeyId;
use mr_core::model::ClientKey;

use crate::output::{all_labels, parse_choice, print_json, say, CliError, Table};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum KeyCmd {
    /// Create a client key. The plaintext is printed once (bare on stdout with --print).
    Create(CreateArgs),
    /// List keys: id, label, prefix, permissions. Never a key or its hash.
    List,
    /// Rotate a key in place; the replacement plaintext is printed once. This invalidates the old key.
    Rotate {
        /// Key id or label.
        id: String,
        /// Print only the bare key on stdout.
        #[arg(long)]
        print: bool,
    },
    /// Re-enable a disabled key.
    Enable {
        /// Key id.
        id: String,
    },
    /// Disable a key (rejected at authentication, before routing).
    Disable {
        /// Key id.
        id: String,
    },
    /// Delete a key from the configuration.
    Remove {
        /// Key id.
        id: String,
    },
}

#[derive(clap::Args, Debug)]
pub struct CreateArgs {
    /// Human label, for example `my-editor`.
    #[arg(long)]
    pub label: Option<String>,
    /// Print only the bare key on stdout (for `$(...)` capture); the confirmation text moves to
    /// stderr. Without it the key is printed once inside a human-readable block.
    #[arg(long)]
    pub print: bool,
    /// Restrict to these model ids/patterns (comma-separated or repeated).
    #[arg(long = "allow-models", value_name = "PATTERNS")]
    pub allow_models: Vec<String>,
    /// Restrict to these routes (`chat.completions`, ...).
    #[arg(long = "allow-routes", value_name = "ROUTES")]
    pub allow_routes: Vec<String>,
    /// Restrict to these combos (by name or id; comma-separated or repeated).
    #[arg(long = "allow-combos", value_name = "COMBOS")]
    pub allow_combos: Vec<String>,
    /// Per-key request budget (0 = unlimited).
    #[arg(long, value_name = "N")]
    pub limit_requests: Option<u64>,
    /// Requests per second rate limit (0 = unlimited).
    #[arg(long, value_name = "N")]
    pub rps: Option<u64>,
    /// Requests per minute rate limit (0 = unlimited).
    #[arg(long, value_name = "N")]
    pub rpm: Option<u64>,
    /// Requests per day rate limit (0 = unlimited).
    #[arg(long, value_name = "N")]
    pub rpd: Option<u64>,
    /// Requests per week rate limit (0 = unlimited).
    #[arg(long, value_name = "N")]
    pub rpw: Option<u64>,
    /// Enforce rps/rpm/rpd/rpw independently per client IP address.
    #[arg(long = "per-ip")]
    pub per_ip: bool,
    /// Descriptive note.
    #[arg(long)]
    pub note: Option<String>,
}

/// Mint a client key: `mr-` + 50 lowercase hex characters (25 random bytes).
///
/// Cross-crate format: the panel mints exactly this shape, and the relay only ever sees the
/// SHA-256 of whatever string this produced.
pub(crate) fn generate_client_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 25];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("mr-{hex}")
}

/// Lowercase SHA-256 hex — the format the relay accepts (exactly 64 hex characters) and
/// `hash_presented` recomputes on every request.
pub(crate) fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The first seven characters, stored so two keys can be told apart without holding either.
fn key_prefix(plaintext: &str) -> String {
    plaintext.chars().take(7).collect()
}

/// Run a key subcommand.
pub async fn run(cmd: KeyCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        KeyCmd::Create(a) => create(ctx, a),
        KeyCmd::List => list(ctx),
        KeyCmd::Rotate { id, print } => rotate(ctx, &id, print),
        KeyCmd::Enable { id } => set_enabled(ctx, &id, true),
        KeyCmd::Disable { id } => set_enabled(ctx, &id, false),
        KeyCmd::Remove { id } => remove(ctx, &id),
    }
}

// ---------------------------------------------------------------------------
// create
// ---------------------------------------------------------------------------

/// Split comma-separated flag values into a de-duplicated list.
fn split_patterns(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for spec in values {
        for piece in spec.split(',') {
            let piece = piece.trim();
            if !piece.is_empty() && !out.iter().any(|x| x == piece) {
                out.push(piece.to_owned());
            }
        }
    }
    out
}

/// `--allow-routes` spellings: the dotted `RouteKind::as_str` form the relay's `permits` actually
/// compares against, the kebab `as_config_key` form the REST surface uses, then the obvious
/// colloquialisms.
///
/// Both canonical forms are matched through [`RouteKind::ALL`] rather than listed by hand, so a
/// route appended to the enum is accepted here without another edit — and `images-edits`,
/// `video-create`, `realtime-calls` and `search` work for the same reason.
fn parse_route(raw: &str) -> Option<RouteKind> {
    let lower = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    RouteKind::ALL
        .iter()
        .copied()
        .find(|r| r.as_str() == lower || r.as_config_key() == lower)
        .or(match lower.as_str() {
            "chat" | "chat-completions" | "completions" => Some(RouteKind::ChatCompletions),
            "response" | "responses" | "responses-api" => Some(RouteKind::Responses),
            "embedding" | "embeddings" => Some(RouteKind::Embeddings),
            "audio-transcription" | "audio-transcriptions" | "transcription" | "transcriptions" => {
                Some(RouteKind::AudioTranscription)
            }
            "audio-speech" | "speech" | "tts" => Some(RouteKind::AudioSpeech),
            "image" | "images" | "image-generation" | "images-generation" => {
                Some(RouteKind::ImagesGenerations)
            }
            "model" | "models" => Some(RouteKind::Models),
            "message" | "messages" => Some(RouteKind::Messages),
            "count-tokens" | "messages-count-tokens" => Some(RouteKind::CountTokens),
            _ => None,
        })
}

/// `--allow-models` entries must name something real (or be a glob): a restriction that
/// accidentally matches nothing locks the key out silently, which is worse than refusing it.
fn check_allow_models(cfg: &Config, patterns: &[String]) -> Result<(), CliError> {
    if patterns.is_empty() {
        return Ok(());
    }
    let reachable_ids = cfg.reachable_model_ids();
    let reachable_qualified = cfg.reachable_models();
    let unknown: Vec<String> = patterns
        .iter()
        .filter(|p| {
            if p.contains('*') || p.contains('?') {
                return false; // a glob is a deliberate pattern, not a name to verify
            }
            !(cfg.combo(p).is_some()
                || cfg.provider(p).is_some()
                || reachable_ids.iter().any(|m| m == *p)
                || reachable_qualified.iter().any(|m| m == *p))
        })
        .cloned()
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(CliError::validation(format!(
            "--allow-models names nothing this router can reach: {}",
            unknown.join(", ")
        ))
        .with_detail(
            "entries must be a combo, a provider, a model the config knows, or a glob like \
             `gpt-*`",
        ))
    }
}

/// Build the key record and its plaintext without touching the config. Everything that could be
/// refused (route spellings, unreachable model patterns) is refused here, so `create` either
/// validates everything up front or writes nothing.
fn build_key(cfg: &Config, args: &CreateArgs) -> Result<(ClientKey, String), CliError> {
    let allow_models = split_patterns(&args.allow_models);
    check_allow_models(cfg, &allow_models)?;

    let mut allow_routes: Vec<String> = Vec::new();
    for spec in &args.allow_routes {
        for piece in spec.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let route: RouteKind = parse_choice(
                "--allow-routes",
                piece,
                &all_labels(&RouteKind::ALL),
                parse_route,
            )?;
            if !allow_routes.iter().any(|r| r == route.as_str()) {
                allow_routes.push(route.as_str().to_owned());
            }
        }
    }

    let mut allow_combos: Vec<String> = Vec::new();
    for spec in &args.allow_combos {
        for piece in spec.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let known = cfg
                .combos
                .iter()
                .any(|combo| combo.name == piece || combo.id.as_str() == piece);
            if !known {
                return Err(CliError::validation(format!(
                    "--allow-combos: no combo named or identified by \"{piece}\" is configured"
                )));
            }
            if !allow_combos.iter().any(|c| c == piece) {
                allow_combos.push(piece.to_owned());
            }
        }
    }

    let plaintext = generate_client_key();
    let limits = mr_core::model::KeyLimits {
        rps: args.rps.unwrap_or(0),
        rpm: args.rpm.unwrap_or(0),
        rpd: args.rpd.unwrap_or(0),
        rpw: args.rpw.unwrap_or(0),
        per_ip: args.per_ip,
        ..Default::default()
    };
    let key = ClientKey {
        id: ClientKeyId::generate(),
        label: args.label.clone().unwrap_or_else(|| "default".to_owned()),
        owner: None,
        key_hash: sha256_hex(&plaintext),
        prefix: Some(key_prefix(&plaintext)),
        enabled: true,
        allow_models,
        allow_routes,
        allow_combos,
        limit_requests: args.limit_requests.unwrap_or(0),
        limits,
        note: args.note.clone(),
    };
    Ok((key, plaintext))
}

/// `key list`'s view of one key: everything the human table shows, `key_hash` removed — the same
/// redaction `manarouter-conductor`'s GET view performs. No key, no hash, no way.
fn sanitized(key: &ClientKey) -> serde_json::Value {
    let mut v = serde_json::to_value(key).unwrap_or(serde_json::Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.remove("key_hash");
    }
    v
}

/// Print a freshly created key on its own line, without panicking if nobody is reading.
///
/// `println!` panics on a broken pipe (`mr key create --print | head -c 0`), which exits 101 —
/// outside this tool's documented 0–4 range — *after* the key has been committed and can no longer
/// be shown. A write error is reported as an ordinary failure that says what actually happened.
fn print_plaintext(plaintext: &str) -> Result<(), CliError> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = writeln!(stdout, "{plaintext}").and_then(|()| stdout.flush()) {
        return Err(
            CliError::failure(format!("the key was stored, but printing it failed: {e}"))
                .with_detail(
                "the plaintext cannot be shown again; run `mr key rotate` to issue a replacement",
            ),
        );
    }
    Ok(())
}

fn create(ctx: &Ctx, args: CreateArgs) -> Result<(), CliError> {
    require_json_key_print(ctx, args.print)?;
    let mut cfg = ctx.load()?;
    let (key, plaintext) = build_key(&cfg, &args)?;
    let label = key.label.clone();
    let key_json = sanitized(&key);
    cfg.client_keys.push(key);
    let out = ctx.save(&cfg)?;

    if ctx.json {
        // `--json` is the path that gets captured in scripts and logs, so it carries the plaintext
        // only when the operator also asked for it with `--print`. Without that, a key would leak
        // into every CI log that ran `mr key create --json`.
        let mut doc = key_json;
        doc["plaintext"] = serde_json::Value::String(plaintext);
        return ctx.finish(&out, Vec::new(), doc);
    }
    if args.print {
        // Bare stdout — exactly what `$(mr key create --print)` captures. Everything else the
        // operator should know goes to stderr so the capture stays clean.
        print_plaintext(&plaintext)?;
        eprintln!(
            "key `{label}` stored; config {}, snapshot {}",
            out.config.display(),
            out.snapshot.display()
        );
        eprintln!("the key above is shown once and never again");
        return Ok(());
    }
    ctx.finish(
        &out,
        vec![
            format!("{plaintext} (shown once, never again)"),
            format!(
                "key `{label}` stored; config {}, snapshot {}",
                out.config.display(),
                out.snapshot.display()
            ),
        ],
        doc_root(&key_json, &plaintext),
    )
}

/// The `--json` document for a successful create: the redacted key plus its one-time plaintext.
fn doc_root(key_json: &serde_json::Value, plaintext: &str) -> serde_json::Value {
    let mut doc = key_json.clone();
    if let Some(obj) = doc.as_object_mut() {
        obj.insert(
            "plaintext".into(),
            serde_json::Value::String(plaintext.to_owned()),
        );
    }
    doc
}

// ---------------------------------------------------------------------------
// list / enable / disable / remove
// ---------------------------------------------------------------------------

fn list(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    if ctx.json {
        let rows: Vec<serde_json::Value> = cfg.client_keys.iter().map(sanitized).collect();
        return print_json(&rows);
    }
    let mut t = Table::new([
        "ID", "LABEL", "PREFIX", "MODELS", "ROUTES", "COMBOS", "LIMIT", "ENABLED",
    ]);
    for k in &cfg.client_keys {
        t.row(vec![
            k.id.as_str().to_owned(),
            k.label.clone(),
            k.prefix.clone().unwrap_or_default(),
            if k.allow_models.is_empty() {
                "(all)".to_owned()
            } else {
                k.allow_models.join(", ")
            },
            if k.allow_routes.is_empty() {
                "(all)".to_owned()
            } else {
                k.allow_routes.join(", ")
            },
            if k.allow_combos.is_empty() {
                "(all)".to_owned()
            } else {
                k.allow_combos.join(", ")
            },
            format_key_limit(k),
            if k.enabled { "yes" } else { "no" }.to_owned(),
        ]);
    }
    t.print();
    if cfg.client_keys.is_empty() {
        say("no client keys; `mr key create --label my-editor` mints one (printed once)");
    }
    Ok(())
}

/// A concise summary of a key's flat and rate limits for `mr key list`.
fn format_key_limit(key: &ClientKey) -> String {
    let mut parts = Vec::new();
    if key.limit_requests > 0 {
        parts.push(format!("{} total", key.limit_requests));
    }
    for (n, suffix) in [
        (key.limits.rps, "rps"),
        (key.limits.rpm, "rpm"),
        (key.limits.rpd, "rpd"),
        (key.limits.rpw, "rpw"),
    ] {
        if n > 0 {
            parts.push(format!("{n}{suffix}"));
        }
    }
    if parts.is_empty() {
        return "unlimited".to_owned();
    }
    if key.limits.per_ip && key.limits.has_rate_limits() {
        format!("{} (per-ip)", parts.join(", "))
    } else {
        parts.join(", ")
    }
}

/// A key by id first, then by label (labels are not unique; the first match wins and the id is
/// what scripts should use).
fn find_key<'a>(cfg: &'a Config, id: &str) -> Result<&'a ClientKey, CliError> {
    cfg.client_keys
        .iter()
        .find(|k| k.id.as_str() == id)
        .or_else(|| cfg.client_keys.iter().find(|k| k.label == id))
        .ok_or_else(|| {
            let known: Vec<&str> = cfg.client_keys.iter().map(|k| k.label.as_str()).collect();
            let mut e = CliError::not_found(format!("no client key `{id}`"));
            if known.is_empty() {
                e = e.with_detail("no keys exist yet; create one with `mr key create`");
            } else {
                e = e.with_detail(format!("labels: {}", known.join(", ")));
            }
            e
        })
}

fn find_key_mut(cfg: &mut Config, id: &str) -> Result<(usize, String), CliError> {
    let position = cfg
        .client_keys
        .iter()
        .position(|k| k.id.as_str() == id)
        .or_else(|| cfg.client_keys.iter().position(|k| k.label == id))
        .ok_or_else(|| {
            let known: Vec<&str> = cfg.client_keys.iter().map(|k| k.label.as_str()).collect();
            let mut e = CliError::not_found(format!("no client key `{id}`"));
            if known.is_empty() {
                e = e.with_detail("no keys exist yet; create one with `mr key create`");
            } else {
                e = e.with_detail(format!("labels: {}", known.join(", ")));
            }
            e
        })?;
    Ok((position, cfg.client_keys[position].id.as_str().to_owned()))
}

fn rotate(ctx: &Ctx, id: &str, print: bool) -> Result<(), CliError> {
    require_json_key_print(ctx, print)?;
    let mut cfg = ctx.load()?;
    let (position, key_id) = find_key_mut(&mut cfg, id)?;
    let plaintext = generate_client_key();
    let key = &mut cfg.client_keys[position];
    key.key_hash = sha256_hex(&plaintext);
    key.prefix = Some(key_prefix(&plaintext));
    let label = key.label.clone();
    let key_json = sanitized(key);
    let out = ctx.save(&cfg)?;

    if ctx.json {
        let mut doc = key_json;
        doc["plaintext"] = serde_json::Value::String(plaintext);
        return ctx.finish(&out, Vec::new(), doc);
    }
    if print {
        print_plaintext(&plaintext)?;
        eprintln!("key `{label}` ({key_id}) rotated; previous key is invalid");
        eprintln!("the replacement is shown once and never again");
        return Ok(());
    }
    ctx.finish(
        &out,
        vec![format!(
            "{plaintext} (shown once; previous key is now invalid)"
        )],
        serde_json::json!({"id": key_id, "label": label, "rotated": true}),
    )
}

fn require_json_key_print(ctx: &Ctx, print: bool) -> Result<(), CliError> {
    if ctx.json && !print {
        return Err(CliError::validation(
            "add --print to create or rotate a key with --json; the plaintext is available only once",
        ));
    }
    Ok(())
}

fn set_enabled(ctx: &Ctx, id: &str, enabled: bool) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    let (position, key_id) = find_key_mut(&mut cfg, id)?;
    cfg.client_keys[position].enabled = enabled;
    let label = cfg.client_keys[position].label.clone();
    let out = ctx.save(&cfg)?;
    let state = if enabled { "enabled" } else { "disabled" };
    ctx.finish(
        &out,
        vec![format!("key `{label}` ({key_id}) {state}")],
        serde_json::json!({ "id": key_id, "label": label, "enabled": enabled }),
    )
}

fn remove(ctx: &Ctx, id: &str) -> Result<(), CliError> {
    let mut cfg = ctx.load()?;
    // Read what the caller asked for before removing it, so the report names the real key even
    // when they typed a label.
    let label = find_key(&cfg, id)?.label.clone();
    let (position, key_id) = find_key_mut(&mut cfg, id)?;
    cfg.client_keys.remove(position);
    let out = ctx.save(&cfg)?;
    ctx.finish(
        &out,
        vec![format!(
            "key `{label}` ({key_id}) removed; callers holding it are refused from now on"
        )],
        serde_json::json!({ "id": key_id, "label": label, "removed": true }),
    )
}
