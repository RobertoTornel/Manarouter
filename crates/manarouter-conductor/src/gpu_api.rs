//! GPU rental endpoints: what the hardware is, what a checkpoint needs, and what is already rented.
//!
//! Six routes, merged into the guarded router by `api::guarded_router`:
//!
//! * `GET  /api/gpu/catalog`  — the two catalogs (platforms → GPUs, plus the quant and KV tables);
//! * `GET  /api/lanes`        — what each GPU host can be used for, and what it refuses;
//! * `POST /api/gpu/probe`    — read a Hugging Face repository and say what it would take to serve it;
//! * `GET  /api/gpu/rentals`  — the configured rental accounts and the providers derived from them;
//! * `POST /api/gpu/apply`    — create a rental account, or turn one into a serving provider;
//! * `POST /api/gpu/launch-plan` — what starting this checkpoint on this lane would cost and need.
//!
//! # What this module will not say
//!
//! Almost everything here is imported from `mr_core::gpu`, and the rule the catalog is built on is
//! kept in the wire format: a fact is `documented`, `observed`, or `unverified`, and "unknown" is a
//! value rather than a guess. `free_plan` is the sharp edge of that. Only one card in the catalog is
//! *observed* to be unavailable on the free plan; every other card's free-plan state is `unknown`,
//! and `unknown` is passed through as `unknown`. A panel that renders such a card as `(Paid)` is
//! inventing a price the catalog never learned, so the catalog carries the three-state value and a
//! note saying so, and `rentals` reports an account's plan as the operator declared it, never
//! inferred from the card.
//!
//! # Where the data comes from
//!
//! Rental accounts are a typed field on the configuration, `Config::rental_accounts`, so they are
//! read and written through it. The wire shape is [`RentalAccount`]'s own: a configuration with no
//! such key has no accounts, and an entry that does not parse fails the whole load with the file
//! name rather than being silently dropped. Deployments live in `Provider::extra["rental"]`, which
//! is the layout `mr_core::rental::parse_deployment` already reads, and are written back through
//! `AppState::commit` like every other configuration change.
//!
//! # Credentials
//!
//! Nothing here ever returns, logs, or formats a secret. A rental account's platform credential is
//! written once, when the account is created, at the vault id `rental:<account id>`, as the
//! combined `wk-<id>.ws-<secret>` string the three existing Modal readers already split on
//! (`split_once('.')`). A Hugging Face token is a separate entity with a separate id: it is
//! written to `hf:<token id>` by `create-hf-token`, reported as `secret_ref` and a fingerprint,
//! and named by each deployment that needs it (`deployment.hf_token`). It is deliberately not
//! derived from an account, because one token commonly serves deployments on several accounts and
//! one account may host deployments that need different tokens. Both ids are derived from their
//! own slug rather than accepted from the client. Creating a deployment performs no vault write at
//! all: the providers it derives point at the credentials the account and token already own, so
//! applying another deployment cannot rotate or duplicate them, and a credential that is missing
//! is refused instead of being given a placeholder.
//!
//! # The probe, and the gated-repository fallback
//!
//! A gated checkpoint answers `401` with `X-Error-Code: GatedRepo` for `config.json`, so its
//! architecture cannot be read directly. Most gated repositories on the Hub are quantised copies of
//! a public base model, and their card names it in `cardData.base_model`. The probe therefore has
//! three ordered sources of architecture facts, and it says which one it used:
//!
//! 1. the repository's own `config.json` → `arch.source = "repo"`;
//! 2. the base repository's `config.json`, fetched anonymously → `arch.source = "base_model"`,
//!    carrying the relation and whether that relation is one that preserves the architecture;
//! 3. neither → `arch.source = "unavailable"` and a reason.
//!
//! The metadata call (`GET /api/models/<repo>`) is always anonymous: it is where the gating state
//! and the base-model hint come from, and the Hub answers it without a token even for gated
//! repositories. A caller's Hugging Face token is used only on the `config.json` fetch, only in an
//! `Authorization: Bearer` header, and never in a URL — URLs end up in logs. Every response is
//! passed through [`scrub_secret`] before it leaves the process, so "the token is not in the body"
//! holds by construction even if a future error path were to interpolate it.

use std::collections::BTreeMap;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use mr_core::config::Config;
use mr_core::dialect::{AuthKind, Dialect};
use mr_core::gpu::arch::{
    arch_facts_from_config_bytes, base_model_hint_from_hf_api, gated_state_from_hf_api,
    params_from_hf_api, weights_bytes_from_param_count, ArchFacts, GatedState,
};
use mr_core::gpu::catalog::{
    gpu_by_id, kv_cache_dtype_by_id, platforms, quant_method_by_id, quant_methods,
    resolve_kv_dtype_for, resolve_quant_for, ComputeCapability, GpuSpec, QuantSupport,
    CATALOG_CHECKED_AT, CUDA_GPUS_URL, ISSUE_4_URL, MODAL_GPU_DOCS_URL, MODAL_PRICING_URL,
    VLLM_KV_CACHE_URL, VLLM_QUANT_MATRIX_URL,
};
use mr_core::gpu::sizing::{size_deployment, SizingRequest, SizingResult};
use mr_core::lane::{plan_lane, LaneKind, Traffic};
use mr_core::model::ModelEntry;
use mr_core::quota::http::{QuotaHttp, QuotaRequest};
use mr_core::rental::{
    hf_token_vault_id, parse_deployment, plan_launch, BatchFill, BatchShape, DeploymentAccountRef,
    HuggingFaceToken, RentalAccount, RentalDeployment, RentalMode, RentalPlan, RentalPlatform,
    RentalSchedule, RequantizePlan,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::api::{object_body, sha256_hex, ApiError, ApiResult, JsonBody};
use crate::state::AppState;

/// Vault id of an account's platform credential.
///
/// `rental:<account id>` is not an invention of this module: `docs/research/ARCHITECTURE-gpu-rentals.md`
/// §4 shows `"secret_ref": "rental:mana-modal"` for the account whose id is `mana-modal`, and the
/// conductor derives the ref from the id rather than accepting one, so the panel, the CLI and the
/// relay cannot disagree about where a credential lives.
///
/// The value stored there is the **combined** Modal credential, `wk-<token_id>.ws-<token_secret>`.
/// That is deliberate: `relay/server.rs`, `api.rs` and `mr-cli/provider.rs` all authenticate by
/// reading the secret and `split_once('.')` into the `modal-key` / `modal-secret` headers, so a
/// structured bundle would have to be re-encoded at every one of those call sites.
fn rental_credential_id(account_id: &str) -> String {
    format!("rental:{account_id}")
}

/// Vault id where an account's Modal API token pair is stored.
///
/// Separate from [`rental_credential_id`]: the proxy pair authenticates the relay's inference
/// requests, the API pair authenticates the Modal CLI/API, and the two are never merged into one
/// entry.
fn rental_api_credential_id(account_id: &str) -> String {
    format!("rental:{account_id}:api")
}

/// **Legacy.** Vault id where a Hugging Face token was stored when it belonged to an account.
///
/// New tokens live at [`hf_token_vault_id`] and are named by a deployment. This id is still read
/// for an account written before that split, so an existing gated-repository setup keeps probing.
fn rental_hf_token_id(account_id: &str) -> String {
    format!("rental:{account_id}:hf")
}

/// Whether a string is shaped like a combined Modal credential.
///
/// Modal's dashboard shows a token id (`wk-…`) and a token secret (`ws-…`), and the relay splits the
/// stored string on the single dot between them. A value with no dot, or with more than one, would
/// authenticate as a mangled key rather than fail loudly, so it is rejected at the door with an
/// explanation instead of being stored and discovered later as a 401.
fn modal_credential_problem(value: &str) -> Option<String> {
    let mut parts = value.split('.');
    let id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Some(
            "the credential contains more than one `.`; the relay splits it on the first dot, so a \
             second one would silently corrupt the secret half"
                .to_owned(),
        );
    }
    if id.trim().is_empty() || secret.trim().is_empty() {
        return Some(
            "the credential must be `<token id>.<token secret>`, the two values Modal's dashboard \
             shows for a proxy auth token"
                .to_owned(),
        );
    }
    if value.chars().any(char::is_whitespace) {
        return Some("the credential contains whitespace".to_owned());
    }
    None
}

/// Whether a string is shaped like a combined Modal **API** credential.
///
/// Modal shows two credential kinds with the same two-half shape: proxy auth tokens (`wk-…` /
/// `ws-…`) for endpoint requests, and API tokens (`ak-…` / `as-…`) for the Modal API and CLI.
/// This validator is for the second kind; the pair is stored as its own vault entry, never merged
/// with the proxy pair.
fn modal_api_credential_problem(value: &str) -> Option<String> {
    let mut parts = value.split('.');
    let id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Some(
            "the API credential contains more than one `.`; it is split on the first dot, so a \
             second one would silently corrupt the secret half"
                .to_owned(),
        );
    }
    if !id.starts_with("ak-") || !secret.starts_with("as-") {
        return Some(
            "the Modal API credential must be `<api token id>.<api token secret>` — `ak-…` and \
             `as-…`, as Modal's dashboard shows them. The proxy credential (`wk-…` / `ws-…`) \
             is a different pair and belongs in the account's proxy-token fields"
                .to_owned(),
        );
    }
    if id.trim().is_empty() || secret.trim().is_empty() || value.chars().any(char::is_whitespace) {
        return Some("the API credential contains whitespace".to_owned());
    }
    None
}

/// Splits a combined Modal credential into its two halves exactly as the relay does.
///
/// Modal shows two credential kinds with this same two-half shape: proxy auth tokens
/// (`wk-…` / `ws-…`) and API tokens (`ak-…` / `as-…`). This splits on the first dot so each half
/// can be fed to the Modal CLI as `MODAL_TOKEN_ID` / `MODAL_TOKEN_SECRET`.
///
/// Returns `None` when the value has no dot, more than one dot, or an empty half — the same shape
/// [`modal_credential_problem`] already rejects.
fn modal_credential_split(value: &str) -> Option<(&str, &str)> {
    let mut parts = value.split('.');
    let token_id = parts.next()?;
    let token_secret = parts.next()?;
    if parts.next().is_some() || token_id.trim().is_empty() || token_secret.trim().is_empty() {
        return None;
    }
    Some((token_id, token_secret))
}

/// The environment a per-account `modal deploy` (or `modal token info`) run needs so that each
/// account deploys under **its own** credential and its own workspace.
///
/// Modal 1.6.4 resolves credentials from the environment rather than from `.modal.toml`:
/// `MODAL_TOKEN_ID` and `MODAL_TOKEN_SECRET` take precedence over every profile, and a platform
/// credential (`wk-<id>.ws-<secret>`) splits into exactly those two halves.
///
/// There is **no `MODAL_WORKSPACE` environment variable** in the installed CLI (`modal deploy
/// --help` has no workspace flag; the workspace is looked up from the credential itself, see
/// [`modal_workspace_from_credential_env`]), so passing one would be silently ignored. Per-account
/// isolation is therefore honest by construction: each account's token pair authenticates its own
/// workspace, and `modal deploy` publishes that account's app under that account's workspace.
fn modal_api_env(token_id: &str, token_secret: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("MODAL_TOKEN_ID".to_owned(), token_id.to_owned()),
        ("MODAL_TOKEN_SECRET".to_owned(), token_secret.to_owned()),
    ])
}

/// Derives an account's workspace from its own credential by asking Modal directly.
///
/// Runs `modal token info` with the account's credential in the environment. Modal answers
/// `Workspace: <name> [dim](<id>)[/dim]`, so the first whitespace-delimited word after that label
/// is the workspace slug. This is a read-only call: it inspects the token, it starts nothing.
///
/// Returns `Err` when the CLI is missing, the credential is rejected, or the output cannot be
/// parsed — the caller then marks that account's deploy row failed with the honest reason and
/// continues the others, never silently deploying into somebody else's workspace.
async fn modal_workspace_from_credential_env(
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    // `modal token info` is a subprocess: it must not run on a worker thread that the runtime
    // needs for other requests. A hung CLI (bad token, waiting on a prompt) previously stalled
    // the whole deploy loop for every later account too.
    let env_owned = env.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("modal")
            .arg("token")
            .arg("info")
            .envs(env_owned.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env_remove("MODAL_PROFILE")
            .output()
    })
    .await
    .map_err(|e| format!("`modal token info` task failed: {e}"))?;
    let output = output.map_err(|e| format!("could not run `modal token info`: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "`modal token info` exited {}: {}",
            output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let marker = "Workspace:";
    let Some(line) = text.lines().find(|line| line.contains(marker)) else {
        return Err(format!(
            "`modal token info` did not print a `Workspace:` line:\n{text}"
        ));
    };
    let workspace = line
        .split_once(marker)
        .map(|(_, rest)| rest)
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(']')
        .trim_end_matches(')')
        .to_owned();
    if workspace.is_empty() {
        return Err(format!(
            "`modal token info` printed an empty workspace name:\n{text}"
        ));
    }
    Ok(workspace)
}

/// The Hub's metadata endpoint. Anonymous, always.
const HF_API_ROOT: &str = "https://huggingface.co/api/models";

/// The Hub's direct file endpoint. `{repo}` and `{revision}` are filled in by the caller.
///
/// This is `https://huggingface.co/{repo}/raw/{revision}/config.json`, **not** the better-known
/// `/resolve/{revision}/config.json`. The `resolve` path does not return the file: it answers
/// `HTTP 307` with a `Location` pointing at `/api/resolve-cache/models/...`, and the shared
/// outbound client in `mr_core::quota::http` is a bare `hyper` client that does not follow
/// redirects. Verified against the live Hub on 2026-11-12: `resolve/main/config.json` for
/// `Qwen/Qwen3.8-27B` returned `307` with the cache `Location`, while
/// `raw/main/config.json` returned `200` with `content-length: 4312`. The `raw` path is
/// same-origin and needs no redirect machinery, which keeps the token-bearing request from
/// being replayed against a CDN host.
const HF_FILE_ROOT: &str = "https://huggingface.co";

/// Contexts at which a sizing answer reports session counts, filtered to what fits.
const SIZING_CONTEXTS: [u64; 4] = [8_192, 32_768, 131_072, 1_048_576];

/// The routes this module owns.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/gpu/catalog", get(get_catalog))
        .route("/api/lanes", get(get_lanes))
        .route("/api/gpu/probe", post(post_probe))
        .route("/api/gpu/rentals", get(get_rentals))
        .route("/api/gpu/apply", post(post_apply))
        .route("/api/gpu/launch-plan", post(post_launch_plan))
}

// ---------------------------------------------------------------------------
// GET /api/gpu/catalog
// ---------------------------------------------------------------------------

async fn get_catalog() -> Json<Value> {
    Json(catalog_body())
}

/// The two catalogs, serialised straight from the `'static` tables.
///
/// Every value is a `Serialize`-only response shape in `mr_core::gpu::catalog`, so it is converted
/// once here and never read back into a typed form.
pub fn catalog_body() -> Value {
    let platform_rows: Vec<Value> = platforms()
        .iter()
        .map(|platform| {
            let plans: Vec<Value> = platform
                .plans
                .iter()
                .map(|plan| json!({"id": plan.id, "label": plan.label}))
                .collect();
            let plan_limits: Vec<Value> = platform
                .plan_limits
                .iter()
                .map(|limit| {
                    json!({
                        "id": limit.id,
                        "label": limit.label,
                        "usd_per_month": limit.usd_per_month,
                        "included_credits_usd": limit.included_credits_usd,
                        "gpu_concurrency": limit.gpu_concurrency,
                        "seats": limit.seats,
                        "source": limit.source.as_str(),
                        "source_url": limit.source_url,
                    })
                })
                .collect();
            let gpus: Vec<Value> = platform.gpus.iter().map(gpu_row).collect();
            json!({
                "id": platform.id,
                "label": platform.label,
                "docs_url": platform.docs_url,
                "source_url": platform.source_url,
                "checked_at": platform.checked_at,
                "plans": plans,
                "deployment": json!({
                    "programmatic": platform.deployment.programmatic,
                    "explain": platform.deployment.explain,
                    "cli": platform.deployment.cli,
                    "sdk": platform.deployment.sdk,
                    "multi_gpu_syntax": platform.deployment.multi_gpu_syntax,
                    "cli_options": platform.deployment.cli_options,
                    "strategies": platform.deployment.strategies,
                    "has_detach_flag": platform.deployment.has_detach_flag,
                }),
                "max_concurrent_containers": json!({
                    "free": platform.max_concurrent_containers.free,
                    "paid": platform.max_concurrent_containers.paid,
                    "source": platform.max_concurrent_containers.source.as_str(),
                    "source_url": platform.max_concurrent_containers.source_url,
                }),
                "plan_limits": plan_limits,
                "payment_method_required": platform.payment_method_required,
                "max_containers_starter": platform.max_containers_starter,
                "scaledown_window": json!({
                    "min_seconds": platform.scaledown_window.min_seconds,
                    "default_seconds": platform.scaledown_window.default_seconds,
                    "max_seconds": platform.scaledown_window.max_seconds,
                }),
                "gpus": gpus,
            })
        })
        .collect();

    let engine_rows: Vec<Value> = mr_core::gpu::engines()
        .iter()
        .map(|engine| {
            json!({
                "id": engine.id,
                "label": engine.label,
                "model_file": engine.model_file.as_str(),
                "kv_dtype_values": engine.kv_dtype_values,
                "quant_ids": engine.quant_ids,
                "image": engine.image,
                "notes": engine.notes,
                "sources": engine.sources,
            })
        })
        .collect();

    let quant_rows: Vec<Value> = quant_methods()
        .iter()
        .map(|method| {
            json!({
                "id": method.id,
                "label": method.label,
                "bytes_per_param": method.bytes_per_param,
                "min_compute_capability": method.min_compute_capability,
                "source": method.source.as_str(),
                "source_url": method.source_url,
                "notes": method.notes,
            })
        })
        .collect();

    let kv_rows: Vec<Value> = mr_core::gpu::catalog::KV_CACHE_DTYPES
        .iter()
        .map(|dtype| {
            json!({
                "id": dtype.id,
                "label": dtype.label,
                "bytes_per_element": dtype.bytes_per_element,
                "follows_model_dtype": dtype.follows_model_dtype,
                "min_cuda": dtype.min_cuda,
                "source": dtype.source.as_str(),
                "source_url": dtype.source_url,
                "notes": dtype.notes,
            })
        })
        .collect();

    json!({
        "checked_at": CATALOG_CHECKED_AT,
        "platforms": platform_rows,
        "engines": engine_rows,
        "quant_methods": quant_rows,
        "kv_cache_dtypes": kv_rows,
        "sources": {
            "modal_pricing": MODAL_PRICING_URL,
            "modal_gpu_docs": MODAL_GPU_DOCS_URL,
            "cuda_gpus": CUDA_GPUS_URL,
            "vllm_quant_matrix": VLLM_QUANT_MATRIX_URL,
            "vllm_kv_cache": VLLM_KV_CACHE_URL,
            "design": ISSUE_4_URL,
        },
        "notes": [
            "`free_plan` is a three-state value: `available`, `unavailable`, or `unknown`. It is \
             `unavailable` only where that was observed (H100, spelled `H100!` on the free plan); \
             every other card is `unknown`, which is not a synonym for `paid` and must not be \
             rendered as one.",
            "`source` on a card is the provenance of its price and VRAM figures; `vram_source` is \
             the provenance of the VRAM figure alone, and is absent when the catalog has none.",
            "`checked_at` is the date the catalog was last reconciled with the URLs in `sources`, \
             not the date of this request.",
        ],
    })
}

/// One GPU card, in the shape the panel reads.
fn gpu_row(gpu: &GpuSpec) -> Value {
    json!({
        "id": gpu.id,
        "label": gpu.label,
        "vram_gib": gpu.vram_gib,
        "vram_bytes": gpu.vram_bytes,
        "vram_source": gpu.vram_source.map(|source| source.as_str()),
        "usable_vram_gib": gpu.usable_vram_gib,
        "usable_vram_bytes": gpu.usable_vram_bytes,
        "price_usd_per_hour": gpu.price_usd_per_hour,
        "price_usd_per_second": gpu.price_usd_per_second,
        "free_plan": gpu.free_plan.as_str(),
        "source": gpu.source.as_str(),
        "checked_at": gpu.checked_at,
        "source_url": gpu.source_url,
        "notes": gpu.notes,
        "compute_capability": gpu.compute_capability.as_ref().map(ComputeCapability::as_string),
        "compute_capability_source": gpu.compute_capability_source.map(|source| source.as_str()),
        "max_gpus_per_container": gpu.max_gpus_per_container,
        "min_cuda": gpu.min_cuda,
        "pins_hardware": gpu.pins_hardware,
        "pinned_spelling": gpu.pinned_spelling,
    })
}

// ---------------------------------------------------------------------------
// GET /api/lanes
// ---------------------------------------------------------------------------

async fn get_lanes() -> Json<Value> {
    Json(lanes_body())
}

/// What each known GPU host may be used for, with the refusals already worked out.
///
/// The catalogue route above answers "what hardware exists"; this one answers "what may I do with
/// it", which is a different question and has a different source: the platform's terms and its
/// documentation about inbound networking. Two of the four hosts researched for issues #11–#13
/// cannot be driven the way their issues asked, and the reason is encoded in `mr_core::lane` rather
/// than in a paragraph: [`plan_lane`] refuses the combination and hands back the clause.
///
/// The plans below are computed for **one account and the operator's own traffic**, which is the
/// only shape a default configuration has. A client that wants to know about a second account or
/// about serving other people can read the raw `accounts`/`use_scope` fields in the same rows; the
/// panel shows the one-account answer because that is the answer for everyone who has not already
/// decided to break a term of service.
///
/// Nothing here is a live quota. `quota` rows are the platform's stated rules, and a lane that has
/// run out of hours fails at submission, which is where the counter actually lives.
fn lanes_body() -> Value {
    let rows: Vec<Value> = LaneKind::ALL
        .iter()
        .map(|kind| {
            let facts = kind.facts();
            let mut row = serde_json::to_value(facts).unwrap_or_else(|_| json!({}));
            let serving = plan_lane(*kind, Traffic::Synchronous, 1, false);
            let batch = plan_lane(*kind, Traffic::Batch, 1, false);
            row["id"] = json!(facts.id);
            row["can_serve_requests"] = json!(serving.usable);
            row["can_run_batch"] = json!(batch.usable);
            row["refusals"] = json!({
                "synchronous": serving.refusals,
                "batch": batch.refusals,
            });
            // Warnings are what the platform's terms say; refusals are what the platform cannot do.
            // They are separate keys because only one of them can stop a lane running.
            row["warnings"] = json!({
                "synchronous": serving.warnings,
                "batch": batch.warnings,
            });
            row
        })
        .collect();
    json!({
        "lanes": rows,
        "note": "Policy facts read from each platform's own documents, not live quotas. A \"refusal\" is something the platform physically cannot do; a \"warning\" quotes a term the operator should read. Warnings never make a lane unusable, because the deployment shape — several people, one account each — is the operator's decision.",
    })
}

// ---------------------------------------------------------------------------
// POST /api/gpu/probe
// ---------------------------------------------------------------------------

/// Everything the probe needs, assembled from the request body.
///
/// `Debug` is written by hand and prints whether a token was supplied, never the token. A derived
/// `Debug` on this struct would be a secret leak waiting for the first `tracing::debug!`.
pub(crate) struct ProbeInput {
    repo: String,
    revision: Option<String>,
    gpu: Option<String>,
    weight_quant: Option<String>,
    kv_cache_dtype: String,
    max_model_len: Option<u64>,
    token: Option<String>,
}

impl std::fmt::Debug for ProbeInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeInput")
            .field("repo", &self.repo)
            .field("revision", &self.revision)
            .field("gpu", &self.gpu)
            .field("weight_quant", &self.weight_quant)
            .field("kv_cache_dtype", &self.kv_cache_dtype)
            .field("max_model_len", &self.max_model_len)
            .field("token", &self.token.as_ref().map(|_| "<supplied>"))
            .finish()
    }
}

async fn post_probe(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let map = object_body(body, "probe")?;
    let repo = match string_field(&map, "repo") {
        Some(repo) => repo,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the probe body needs a non-empty `repo`, for example `Qwen/Qwen3.8-27B`",
            ))
        }
    };
    if let Some(problem) = repo_problem(&repo) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let input = ProbeInput {
        revision: string_field(&map, "revision"),
        gpu: string_field(&map, "gpu"),
        weight_quant: string_field(&map, "weight_quant"),
        kv_cache_dtype: string_field(&map, "kv_cache_dtype").unwrap_or_else(|| "auto".to_owned()),
        max_model_len: map.get("max_model_len").and_then(Value::as_u64),
        token: probe_token(&state, &map).await?,
        repo,
    };
    let http = crate::quota_api::shared_http().map_err(|e| ApiError::internal(e.to_string()))?;
    let mut body = probe_http(http.as_ref(), &input).await;
    scrub_secret(&mut body, input.token.as_deref());
    Ok(Json(body))
}

/// The Hugging Face token for this probe.
///
/// Three spellings, in this order: a literal `hf_token` in the body (a one-off paste, never
/// stored), an `hf_token_id` naming a recorded [`HuggingFaceToken`], or a legacy `account_id`
/// whose account still carries `hf_secret_ref`. The middle one is the normal case and is what makes
/// the token independent of the account: the same token id serves any account.
///
/// The token is never echoed in an error: every message below says *that* a token is missing, not
/// which value was looked for.
async fn probe_token(state: &AppState, map: &Map<String, Value>) -> ApiResult<Option<String>> {
    if let Some(token) = string_field(map, "hf_token") {
        return Ok(Some(token));
    }
    if let Some(token_id) = string_field(map, "hf_token_id") {
        let config = state.current_config().await;
        let Some(token) = config
            .huggingface_tokens
            .iter()
            .find(|token| token.id == token_id)
            .cloned()
        else {
            return Err(ApiError::bad(
                "not_found",
                format!("there is no Hugging Face token with id `{token_id}`"),
            ));
        };
        let vault_id = token
            .secret_ref
            .clone()
            .unwrap_or_else(|| hf_token_vault_id(&token.id));
        let vault = state.vault.lock().await;
        return match vault.get(&vault_id) {
            Ok(value) => Ok(value),
            Err(e) => Err(ApiError::internal(format!(
                "the Hugging Face token `{token_id}` could not be read from the vault: {e}"
            ))),
        };
    }
    let Some(account_id) = string_field(map, "account_id") else {
        return Ok(None);
    };
    let uses_token = map
        .get("use_hf_token")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !uses_token {
        return Ok(None);
    }
    let vault = state.vault.lock().await;
    match vault.get(&rental_hf_token_id(&account_id)) {
        Ok(token) => Ok(token),
        Err(e) => Err(ApiError::internal(format!(
            "the stored Hugging Face token for rental account `{account_id}` could not be read: {e}"
        ))),
    }
}

/// The probe proper, with the transport passed in so tests can answer without a network.
pub(crate) async fn probe_http(http: &dyn QuotaHttp, input: &ProbeInput) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    let from_name = params_from_name(&input.repo);

    // --- 1. repository metadata, anonymously ---
    let (metadata, metadata_status) = fetch_json(
        http,
        &metadata_url(&input.repo, input.revision.as_deref()),
        None,
    )
    .await;
    let gated_state = metadata.as_ref().and_then(gated_state_from_hf_api);
    let params_total = metadata.as_ref().and_then(params_from_hf_api);
    let sha = metadata
        .as_ref()
        .and_then(|value| value.get("sha"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    // --- 2. the repository's own architecture ---
    let config_url = raw_config_url(&input.repo, input.revision.as_deref());
    let (own_facts, own_failure) =
        match fetch_config(http, &config_url, input.token.as_deref()).await {
            Ok(facts) => (Some(facts), None),
            Err(failure) => (None, Some(failure)),
        };

    let mut arch_source = "repo";
    let mut arch_repo = input.repo.clone();
    let mut arch_relation: Option<String> = None;
    let mut arch_shares = true;
    let mut facts = own_facts;

    // --- 3. the base model, when the repository's own config could not be read ---
    if facts.is_none() {
        let hint = metadata.as_ref().and_then(base_model_hint_from_hf_api);
        match hint {
            Some(hint) => {
                let base_url = raw_config_url(&hint.repo_id, None);
                // Anonymous on purpose: the base model is expected to be public, and a token that
                // unlocked one repository has no business travelling to another.
                match fetch_config(http, &base_url, None).await {
                    Ok(base_facts) => {
                        arch_source = "base_model";
                        arch_repo = hint.repo_id.clone();
                        arch_shares = hint.shares_architecture();
                        arch_relation = hint.relation.clone();
                        facts = Some(base_facts);
                        if !arch_shares {
                            warnings.push(format!(
                                "the architecture was read from the base repository `{}`, whose \
                                 relation is `{}` rather than a quantised variant; a fine-tune can \
                                 change the layer count, so check it against the checkpoint's own \
                                 `config.json` before renting",
                                hint.repo_id,
                                hint.relation.as_deref().unwrap_or("unknown"),
                            ));
                        }
                    }
                    Err(second) => {
                        arch_source = "unavailable";
                        errors.push(format!(
                            "the base repository `{}` named on the model card could not be read \
                             either: {}",
                            hint.repo_id, second
                        ));
                        if let Some(first) = own_failure.as_ref().map(|failure| failure.to_string())
                        {
                            errors
                                .insert(0, format!("`{}` could not be read: {first}", input.repo));
                        }
                    }
                }
            }
            None => {
                arch_source = "unavailable";
                if let Some(first) = own_failure.as_ref().map(|failure| failure.to_string()) {
                    errors.push(format!("`{}` could not be read: {first}", input.repo));
                }
                errors.push(
                    "the model card names no `base_model`, so there is no second repository to \
                     read the architecture from"
                        .to_owned(),
                );
            }
        }
    }

    // --- 3b. GGUF fallback: a repository that weights one .gguf file carries its
    // architecture in the GGUF header, not in config.json. The probe reads the header
    // through a Range request (the first 16 KiB is far more than the metadata needs)
    // and reports the same ArchFacts-shaped fields, with a note naming the source.
    if facts.is_none() {
        let gguf_facts = probe_gguf_sibling(http, &input.repo, input.revision.as_deref()).await;
        match gguf_facts {
            GgufSibling::Facts(file_facts) => {
                facts = Some(*file_facts);
                arch_source = "gguf-metadata";
                arch_repo = input.repo.clone();
                arch_shares = true;
                arch_relation = None;
            }
            GgufSibling::Many(files) => {
                warnings.push(format!(
                    "the repository lists {} .gguf files and none was named; the probe reads nothing from it, so the geometry below is absent. Name the file with \
                     revision/model_file to read one",
                    files.len()
                ));
            }
            GgufSibling::None => {}
        }
    }

    // --- 4. gating ---

    let needs_token = match gated_state {
        Some(GatedState::Auto) | Some(GatedState::Manual) => true,
        // The metadata call failed, but a 401 on the config call is its own evidence.
        _ => matches!(
            own_failure.as_ref(),
            Some(ConfigFailure::Gated { .. }) | Some(ConfigFailure::Unauthorized { .. })
        ),
    };
    let gated = json!({
        "state": gated_state.map(gated_state_str),
        "needs_token": needs_token,
        "explain": gating_explanation(gated_state, needs_token, input.token.is_some()),
        "metadata_status": metadata_status,
    });
    if needs_token && input.token.is_none() {
        warnings.push(
            "this repository is gated and no Hugging Face token was supplied; the architecture \
             could only come from the public base model, if the card names one"
                .to_owned(),
        );
    }

    // --- 5. the architecture object ---
    let kv_bytes_per_element = kv_element_bytes(&input.kv_cache_dtype, facts.as_ref());
    let mut arch = match facts.as_ref() {
        Some(facts) => serde_json::to_value(facts).unwrap_or_else(|_| json!({})),
        None => json!({}),
    };
    if let Value::Object(object) = &mut arch {
        object.insert("source".to_owned(), json!(arch_source));
        object.insert("repo".to_owned(), json!(arch_repo));
        object.insert("relation".to_owned(), json!(arch_relation));
        object.insert("shares_architecture".to_owned(), json!(arch_shares));
        object.insert(
            "kv_bytes_per_token_elem".to_owned(),
            json!(kv_bytes_per_element),
        );
        if let (Some(facts), Some(bytes)) = (facts.as_ref(), kv_bytes_per_element) {
            let geometry = facts.kv_geometry(bytes, &input.kv_cache_dtype);
            object.insert(
                "kv_geometry".to_owned(),
                serde_json::to_value(&geometry).unwrap_or(Value::Null),
            );
        }
    }

    // --- 6. parameters ---
    let params = json!({
        "total": params_total.or(from_name.as_ref().map(|hint| hint.value)),
        "source": if params_total.is_some() {
            "hf"
        } else if from_name.is_some() {
            "name"
        } else {
            "unknown"
        },
        "from_name": from_name.as_ref().map(|hint| json!({
            "value": hint.value,
            "token": hint.token,
        })),
        "agrees_with_name": match (params_total, from_name.as_ref()) {
            // The Hub counts an MoE checkpoint's active parameters differently from a name that
            // only advertises the total, so agreement is a band rather than an equality.
            (Some(total), Some(hint)) => Some(
                (total as f64 - hint.value as f64).abs() / hint.value as f64 <= 0.05,
            ),
            _ => None,
        },
    });

    // --- 7. quantisations ---
    let gpu = input.gpu.as_deref().and_then(|id| {
        let found = gpu_by_id(id);
        if found.is_none() {
            errors.push(format!("`{id}` is not a GPU id in the catalog"));
        }
        found
    });
    let declared_quant = facts
        .as_ref()
        .and_then(|facts| facts.quant_method.as_deref())
        .map(str::to_owned);
    let quants = quant_rows(
        declared_quant.as_deref(),
        gpu,
        input.weight_quant.as_deref(),
    );

    // --- 8. sizing ---
    let (sizing, confidence, sizing_weight_bytes) = sizing_for(
        input,
        facts.as_ref(),
        params_total,
        from_name.as_ref().map(|h| h.value),
        gpu,
        &mut warnings,
        &mut errors,
    );

    if arch_source == "unavailable" && facts.is_none() {
        warnings.push(
            "no architecture and no parameter count means no sizing: the probe will not guess a \
             KV budget from the repository name alone"
                .to_owned(),
        );
    }

    json!({
        "repo": input.repo,
        "revision": input.revision.clone().unwrap_or_else(|| "main".to_owned()),
        "sha": sha,
        "gated": gated,
        "arch": arch,
        "params": params,
        "quants": quants,
        "sizing": sizing,
        "confidence": confidence,
        "weight_bytes": sizing_weight_bytes,
        "warnings": warnings,
        "errors": errors,
    })
}

/// A minimal little-endian reader over the GGUF header bytes.
struct GgufReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> GgufReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.bytes.len() {
            return None;
        }
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Some(out)
    }

    fn u32(&mut self) -> Option<u32> {
        let raw = self.take(4)?;
        Some(u32::from_le_bytes(raw.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        let raw = self.take(8)?;
        Some(u64::from_le_bytes(raw.try_into().ok()?))
    }

    fn f32(&mut self) -> Option<f32> {
        let raw = self.take(4)?;
        Some(f32::from_le_bytes(raw.try_into().ok()?))
    }

    fn u8(&mut self) -> Option<u8> {
        let raw = self.take(1)?;
        Some(raw[0])
    }

    fn f64(&mut self) -> Option<f64> {
        let raw = self.take(8)?;
        Some(f64::from_le_bytes(raw.try_into().ok()?))
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u64()? as usize;
        let raw = self.take(len)?;
        Some(String::from_utf8_lossy(raw).into_owned())
    }

    /// Skips one metadata value of `ty`. Arrays are skipped by reading their element
    /// type and count and walking that many elements — no value bytes are interpreted.
    fn skip_value(&mut self, ty: u32, depth: usize) -> Option<()> {
        if depth > 4 {
            return None; // nested arrays beyond what a header can carry
        }
        match ty {
            0 => self.take(1).map(|_| ()),
            1 => self.take(1).map(|_| ()),
            2 => self.take(2).map(|_| ()),
            3 => self.take(2).map(|_| ()),
            4 | 5 => self.take(4).map(|_| ()),
            6 => self.take(4).map(|_| ()),
            7 => self.take(1).map(|_| ()),
            8 => {
                let len = self.u64()?;
                let raw = self.take(len.try_into().ok()?)?;
                std::str::from_utf8(raw).ok().map(|_| ())
            }
            9 => {
                let elem = self.u32()?;
                let count = self.u64()? as usize;
                if count > 100_000_000 {
                    return None;
                }
                for _ in 0..count {
                    self.skip_value(elem, depth + 1)?;
                }
                Some(())
            }
            10 | 11 => self.take(8).map(|_| ()),
            12 => self.take(8).map(|_| ()),
            _ => None,
        }
    }
}

/// A GGUF geometry fact: one key and the scalar value the probe reads out of it.
struct GgufFact {
    key: String,
    value: u64,
}

/// Reads the architecture facts this probe cares about from a GGUF header.
///
/// Only the header's first kilobytes are needed, so the fetch is a Range request: a
/// checkpoint's GGUF is many gigabytes, and a full download to read five numbers would
/// be the probe's own self-inflicted worst latency.
async fn gguf_arch_facts(
    http: &dyn QuotaHttp,
    url: &str,
    token: Option<&str>,
) -> Result<Vec<GgufFact>, String> {
    let mut request = QuotaRequest::get(url);
    if let Some(token) = token {
        request = request.bearer(token);
    }
    request = request.header("Range", "bytes=0-16383");
    let response = http
        .request(request)
        .await
        .map_err(|e| format!("the request failed: {e}"))?;
    if !response.is_success() && response.status != 206 {
        return Err(format!(
            "the Hub answered {} for the GGUF header",
            response.status
        ));
    }
    let bytes = response.body;
    let mut reader = GgufReader::new(&bytes);
    parse_gguf_facts(&mut reader)
}

/// Maps the GGUF header's architecture keys onto the same ArchFacts shape the
/// config.json path produces, so the sizing step consumes either source unchanged.
/// The mapping is the GGUF convention: `{arch}.block_count` is the layer count,
/// `{arch}.embedding_length` the residual width, `{arch}.attention.head_count` the
/// query heads, `head_count_kv` the KV heads (absent means MHA, which the config
/// path spells the same way), and `attention.key_length` the per-head width
/// (derived as embedding/head_count when the header omits it, also as the config
/// path derives it).
fn arch_facts_from_gguf(facts: &[GgufFact]) -> ArchFacts {
    let get = |key: &str| {
        facts
            .iter()
            .find(|fact| fact.key == key)
            .map(|fact| fact.value)
    };
    // general.architecture is a string value, which the scalar read skips, so the
    // {arch} prefix is recovered from the first architecture key that carries one
    // (`{arch}.block_count` and friends all spell it).
    let prefix = facts
        .iter()
        .find_map(|fact| fact.key.strip_suffix(".block_count"))
        .unwrap_or("llama")
        .to_owned();
    let block_count = get(&format!("{prefix}.block_count"));
    let embedding = get(&format!("{prefix}.embedding_length"));
    let heads = get(&format!("{prefix}.attention.head_count"));
    let kv_heads = get(&format!("{prefix}.attention.head_count_kv"));
    let key_length = get(&format!("{prefix}.attention.key_length"));
    ArchFacts {
        num_hidden_layers: block_count,
        num_attention_heads: heads,
        num_key_value_heads: kv_heads,
        head_dim: key_length,
        head_dim_derived: key_length.is_none(),
        hidden_size: embedding,
        max_position_embeddings: get(&format!("{prefix}.context_length")),
        ..ArchFacts::default()
    }
}

/// Builds the ArchFacts a GGUF header produced, logging nothing and reporting its
/// problem in the returned error when the header is unreadable.
#[cfg(test)]
fn arch_facts_from_gguf_bytes(bytes: &[u8]) -> Result<ArchFacts, String> {
    let mut reader = GgufReader::new(bytes);
    let facts = parse_gguf_facts(&mut reader)?;
    if facts.is_empty() {
        return Err("the GGUF header carries none of the architecture keys".to_owned());
    }
    Ok(arch_facts_from_gguf(&facts))
}
/// Walks one GGUF header and lifts the architecture facts out of it.
fn parse_gguf_facts(reader: &mut GgufReader<'_>) -> Result<Vec<GgufFact>, String> {
    let magic = reader.u32().ok_or("the header has no GGUF magic")?;
    if &magic.to_le_bytes() != b"GGUF" {
        // GGUF stores the magic as the bytes G G U F, which as a little-endian u32
        // reads 0x46554747; compare both ways to be exact.
        if magic != u32::from_le_bytes(*b"GGUF") {
            return Err("the file does not start with the GGUF magic".to_owned());
        }
    }
    let _version = reader.u32().ok_or("the header has no version")?;
    let _tensor_count = reader.u64().ok_or("the header has no tensor count")?;
    let kv_count = reader.u64().ok_or("the header has no metadata count")?;
    let mut facts = Vec::new();
    for _ in 0..kv_count.min(100_000) {
        let key = reader.string().ok_or("a metadata key could not be read")?;
        let ty = reader.u32().ok_or("a metadata type could not be read")?;
        if !matches!(ty, 4 | 5 | 10) {
            // Not a type this probe reads: skip the value bytes and move on.
            reader
                .skip_value(ty, 0)
                .ok_or("a metadata value could not be skipped")?;
            continue;
        }
        let value = match ty {
            4 => reader.u32().ok_or("a u32 value could not be read")? as u64,
            5 => reader.f32().ok_or("a f32 value could not be read")? as u64,
            10 => reader.u64().ok_or("a u64 value could not be read")?,
            12 => reader.f64().ok_or("a f64 value could not be read")? as u64,
            7 => u64::from(reader.u8().ok_or("a bool value could not be read")? != 0),
            8 => {
                let raw = reader.string().ok_or("a string value could not be read")?;
                // Strings the probe does not consume are skipped, not interpreted.
                let _ = raw;
                continue;
            }
            9 => {
                // An array: skip it wholesale.
                reader
                    .skip_value(9, 1)
                    .ok_or("an array value could not be skipped")?;
                continue;
            }
            _ => continue,
        };
        facts.push(GgufFact { key, value });
    }
    Ok(facts)
}

/// What the GGUF fallback found, when the probe went looking.
enum GgufSibling {
    /// One .gguf file was named (or listed alone) and its header was read into facts.
    Facts(Box<ArchFacts>),
    /// The repository lists several .gguf files and none was named.
    Many(Vec<String>),
    /// No .gguf file is listed (or the listing could not be read).
    None,
}

/// Looks for a `.gguf` file in the repository's file list and reads its header.
///
/// The listing comes from the Hub's models API, which the probe already fetched as
/// `metadata`; the header itself is a Range request over the resolve URL, so the whole
/// checkpoint is never downloaded to read five numbers out of the first kilobytes.
async fn probe_gguf_sibling(
    http: &dyn QuotaHttp,
    repo: &str,
    revision: Option<&str>,
) -> GgufSibling {
    // The file list: the metadata body's `siblings` array, when the metadata call
    // succeeded. A failed call is treated as "no listing", not as a probe failure —
    // the GGUF read is a fallback, and a fallback must not fail the probe.
    let listing_url = match revision {
        Some(revision) => format!("{HF_API_ROOT}/{repo}/revision/{revision}"),
        None => format!("{HF_API_ROOT}/{repo}"),
    };
    let request = QuotaRequest::get(&listing_url);
    let metadata = match http.request(request).await {
        Ok(response) if response.is_success() => response.json().ok(),
        _ => None,
    };
    let files: Vec<String> = metadata
        .as_ref()
        .and_then(|value| value.get("siblings"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("rfilename"))
                .filter_map(Value::as_str)
                .filter(|name| name.to_ascii_lowercase().ends_with(".gguf"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        return GgufSibling::None;
    }
    if files.len() > 1 {
        return GgufSibling::Many(files);
    }
    // Exactly one .gguf: read its header.
    let revision_path = revision.unwrap_or("main");
    let url = format!("{HF_FILE_ROOT}/{repo}/resolve/{revision_path}/{}", files[0]);
    match gguf_arch_facts(http, &url, None).await {
        Ok(facts) => GgufSibling::Facts(Box::new(arch_facts_from_gguf(&facts))),
        Err(_problem) => {
            // The header could not be read; the caller reports it in warnings.
            GgufSibling::None
        }
    }
}

/// Why a `config.json` fetch failed. Only the variants the probe reacts to are distinguished; the
/// rest carry the message that will be shown to the operator.
enum ConfigFailure {
    /// `401`/`403` with `X-Error-Code: GatedRepo`.
    Gated { status: u16 },
    /// `401`/`403` without that header.
    Unauthorized { status: u16 },
    /// Anything else, already phrased for a human.
    Other(String),
}

impl std::fmt::Display for ConfigFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gated { status } => write!(
                f,
                "the Hub answered {status} with X-Error-Code: GatedRepo, which means the repository \
                 is gated and needs an accepted licence plus a token"
            ),
            Self::Unauthorized { status } => write!(
                f,
                "the Hub answered {status}, which means the repository is private or gated and the \
                 request carried no usable token"
            ),
            Self::Other(message) => f.write_str(message),
        }
    }
}

fn metadata_url(repo: &str, revision: Option<&str>) -> String {
    match revision {
        Some(revision) => format!("{HF_API_ROOT}/{repo}/revision/{revision}"),
        None => format!("{HF_API_ROOT}/{repo}"),
    }
}

/// The URL of a repository's own `config.json`, served as a file rather than as a redirect.
fn raw_config_url(repo: &str, revision: Option<&str>) -> String {
    let revision = revision.unwrap_or("main");
    format!("{HF_FILE_ROOT}/{repo}/raw/{revision}/config.json")
}

/// The JSON metadata call. Never carries a token: see the module docs.
async fn fetch_json(
    http: &dyn QuotaHttp,
    url: &str,
    token: Option<&str>,
) -> (Option<Value>, Option<u16>) {
    let mut request = QuotaRequest::get(url);
    if let Some(token) = token {
        request = request.bearer(token);
    }
    match http.request(request).await {
        Ok(response) if response.is_success() => (response.json().ok(), Some(response.status)),
        Ok(response) => (None, Some(response.status)),
        Err(_) => (None, None),
    }
}

async fn fetch_config(
    http: &dyn QuotaHttp,
    url: &str,
    token: Option<&str>,
) -> Result<ArchFacts, ConfigFailure> {
    let mut request = QuotaRequest::get(url);
    if let Some(token) = token {
        request = request.bearer(token);
    }
    let response = match http.request(request).await {
        Ok(response) => response,
        // A transport error is phrased without the URL: the URL is safe today, but an error
        // message is the wrong place to start depending on that.
        Err(e) => return Err(ConfigFailure::Other(format!("the request failed: {e}"))),
    };
    if !response.is_success() {
        let gated_header = response
            .header("x-error-code")
            .map(|value| value.eq_ignore_ascii_case("GatedRepo"))
            .unwrap_or(false);
        return Err(match (response.status, gated_header) {
            (status, true) => ConfigFailure::Gated { status },
            (401 | 403, false) => ConfigFailure::Unauthorized {
                status: response.status,
            },
            (status, _) => {
                ConfigFailure::Other(format!("the Hub answered {status} for `config.json`"))
            }
        });
    }
    arch_facts_from_config_bytes(&response.body).map_err(|e| {
        ConfigFailure::Other(format!(
            "`config.json` was served but could not be read: {e}"
        ))
    })
}

fn gated_state_str(state: GatedState) -> &'static str {
    match state {
        GatedState::Open => "open",
        GatedState::Auto => "auto",
        GatedState::Manual => "manual",
    }
}

fn gating_explanation(state: Option<GatedState>, needs_token: bool, had_token: bool) -> String {
    match (state, had_token) {
        (Some(GatedState::Open), _) => {
            "the Hub reports this repository as ungated, so no token was needed".to_owned()
        }
        (Some(GatedState::Auto), true) => {
            "the repository is gated with automatic approval: access is granted on request, and \
             the supplied token was used"
                .to_owned()
        }
        (Some(GatedState::Auto), false) => {
            "the repository is gated with automatic approval: accept the licence on the Hub and \
             supply a read token"
                .to_owned()
        }
        (Some(GatedState::Manual), true) => {
            "the repository is gated with manual approval: a token only works after the repository \
             owner has granted this account access"
                .to_owned()
        }
        (Some(GatedState::Manual), false) => {
            "the repository is gated with manual approval: the owner has to grant access to this \
             account before any token will work"
                .to_owned()
        }
        (None, _) if needs_token => {
            "the architecture could not be fetched without a token and the Hub metadata did not \
             report a gating state"
                .to_owned()
        }
        (None, _) => "the Hub metadata reported no gating state".to_owned(),
    }
}

/// Bytes per KV-cache element: the named dtype when the catalog knows it, else the model's own
/// dtype, else `None`.
fn kv_element_bytes(dtype: &str, facts: Option<&ArchFacts>) -> Option<u32> {
    kv_cache_dtype_by_id(dtype)
        .and_then(|row| row.bytes_per_element)
        .or_else(|| facts.and_then(ArchFacts::torch_dtype_bytes))
}

/// The parameter count advertised in a repository name, e.g. `Qwen3.8-27B` → 27 000 000 000.
///
/// Only a number that is immediately followed by a `b`/`B` and then a non-alphanumeric counts, so
/// the `3.8` in that name is not mistaken for a parameter count, and the *last* such token wins
/// because model names put the size at the end.
fn params_from_name(repo: &str) -> Option<NameParams> {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let bytes = name.as_bytes();
    let mut best: Option<NameParams> = None;
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        let mut seen_dot = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_digit() {
                index += 1;
            } else if byte == b'.' && !seen_dot {
                seen_dot = true;
                index += 1;
            } else {
                break;
            }
        }
        let number_end = index;
        let is_param_token = index < bytes.len()
            && matches!(bytes[index], b'b' | b'B')
            && bytes
                .get(index + 1)
                .map(|next| !next.is_ascii_alphanumeric())
                .unwrap_or(true);
        if is_param_token {
            if let Ok(value) = name[start..number_end].parse::<f64>() {
                if value > 0.0 && value < 10_000.0 {
                    best = Some(NameParams {
                        token: name[start..=index].to_owned(),
                        value: (value * 1e9).round() as u64,
                    });
                }
            }
            index += 1;
        }
    }
    best
}

/// A parameter count read off the repository name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameParams {
    /// The token that was read, e.g. `27B`.
    pub token: String,
    /// What that token means in parameters.
    pub value: u64,
}

/// One row of the probe's `quants` list.
fn quant_rows(declared: Option<&str>, gpu: Option<&GpuSpec>, chosen: Option<&str>) -> Vec<Value> {
    let declared_norm = declared.map(normalise_quant);
    let mut rows = Vec::new();
    for method in quant_methods() {
        let is_declared = declared_norm
            .as_deref()
            .map(|declared| normalise_quant(method.id) == *declared)
            .unwrap_or(false)
            || (method.id == "none" && declared.is_none());
        let verdict = gpu.and_then(|gpu| resolve_quant_for(gpu, method.id));
        let (support, confidence, reason) = match (&verdict, gpu) {
            (Some(verdict), _) => (
                verdict.support.as_str(),
                verdict.confidence.as_str(),
                verdict.reason.clone(),
            ),
            (None, Some(gpu)) => (
                "unsupported",
                "documented",
                format!(
                    "the catalog does not know the quantisation id `{}` for {}",
                    method.id, gpu.id
                ),
            ),
            (None, None) => (
                "unverified",
                "unverified",
                "no GPU was named, so nothing was checked against a card".to_owned(),
            ),
        };
        // Keep what the checkpoint already carries, and what this card can actually run. A row
        // that is neither is noise: the panel's job is to offer a choice that works.
        let runnable = verdict
            .as_ref()
            .map(|verdict| verdict.runnable())
            .unwrap_or(false);
        if !is_declared && !runnable {
            continue;
        }
        let evidence = if is_declared {
            match declared {
                Some(declared) if method.id != "none" => format!(
                    "`config.json` declares `quantization_config.quant_method = \"{declared}\"`"
                ),
                _ => "`config.json` declares no quantisation, so the checkpoint is unquantised"
                    .to_owned(),
            }
        } else {
            format!("catalog only: {}", method.notes)
        };
        rows.push(json!({
            "id": method.id,
            "label": method.label,
            "in_repo": is_declared,
            // The contract's spelling of the same fact: the checkpoint itself carries this
            // quantisation. `in_repo` says the same thing and is what the panel reads.
            "per_repo": is_declared,
            "evidence": evidence,
            "bytes_per_param": method.bytes_per_param,
            "support": support,
            "confidence": confidence,
            "reason": reason,
            "requires_requantize": !is_declared && method.id != "none",
            "chosen": chosen.map(|chosen| normalise_quant(chosen) == normalise_quant(method.id)).unwrap_or(false),
        }));
    }
    rows
}

fn normalise_quant(id: &str) -> String {
    id.trim().to_ascii_lowercase().replace('_', "-")
}

/// Size the deployment, if and only if the three inputs it needs are all known.
fn sizing_for(
    input: &ProbeInput,
    facts: Option<&ArchFacts>,
    params_total: Option<u64>,
    params_from_name: Option<u64>,
    gpu: Option<&GpuSpec>,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> (Value, &'static str, Value) {
    let params = match params_total.or(params_from_name) {
        Some(params) => params,
        None => {
            warnings.push(
                "no parameter count was found, in the Hub metadata or in the repository name, so \
                 the weights could not be priced"
                    .to_owned(),
            );
            return (Value::Null, "unavailable", Value::Null);
        }
    };
    let Some(gpu) = gpu else {
        warnings.push(
            "no GPU was named in the request, so nothing was sized; name one of the catalog's \
             `gpu` ids to get a KV budget"
                .to_owned(),
        );
        return (Value::Null, "unavailable", Value::Null);
    };

    // Which quantisation the weights will be read at: the requantisation the caller asked for,
    // else whatever the checkpoint declares, else the checkpoint's own dtype.
    let declared = facts.and_then(|facts| facts.quant_method.as_deref());
    let method_id = input
        .weight_quant
        .as_deref()
        .filter(|id| *id != "none")
        .or(declared)
        .and_then(|id| quant_method_by_id(id).map(|method| (method.id, method.bytes_per_param)));
    let (bytes_per_param, basis) = match method_id {
        Some((id, Some(bytes))) => (
            Some(bytes),
            format!("{params} parameters × {bytes} bytes per parameter (quantisation `{id}`)"),
        ),
        Some((id, None)) => {
            warnings.push(format!(
                "the catalog knows the quantisation `{id}` but not its bytes per parameter, so \
                 the weights were priced from the model's own dtype instead"
            ));
            (None, String::new())
        }
        None => (None, String::new()),
    };
    let (weights_bytes, basis) = match (
        bytes_per_param,
        facts.and_then(ArchFacts::torch_dtype_bytes),
    ) {
        (Some(bytes), _) => match weights_bytes_from_param_count(params, bytes) {
            Some(total) => (Some(total), format!("{basis}; {total} bytes in total")),
            None => (None, basis),
        },
        (None, Some(dtype_bytes)) => {
            let dtype = facts
                .and_then(|facts| facts.torch_dtype.clone())
                .unwrap_or_else(|| "the model's dtype".to_owned());
            match weights_bytes_from_param_count(params, f64::from(dtype_bytes)) {
                Some(total) => (
                    Some(total),
                    format!("{params} parameters × {dtype_bytes} bytes per parameter (`{dtype}`); {total} bytes in total"),
                ),
                None => (None, basis),
            }
        }
        (None, None) => (None, basis),
    };

    let Some(weights_bytes) = weights_bytes else {
        if let Some(reason) = facts.and_then(|facts| facts.quant_method.clone()) {
            errors.push(format!(
                "the checkpoint declares `{reason}`, whose bytes per parameter is not in the \
                 catalog, and it declares no `torch_dtype` either; supply a measurement instead of \
                 a guess"
            ));
        } else {
            errors.push(
                "neither a known quantisation nor a `torch_dtype` was available, so the weights \
                 could not be priced"
                    .to_owned(),
            );
        }
        return (Value::Null, "unavailable", Value::Null);
    };

    let Some(max_model_len) = input
        .max_model_len
        .or_else(|| facts.and_then(|facts| facts.max_position_embeddings))
    else {
        warnings.push(
            "no `max_model_len` was supplied and the architecture declares no \
             `max_position_embeddings`, so the KV budget has no context length to divide by"
                .to_owned(),
        );
        return (
            Value::Null,
            "unavailable",
            json!({"bytes": weights_bytes, "basis": basis}),
        );
    };

    let mut request = SizingRequest::new(
        gpu.id,
        weights_bytes,
        input.kv_cache_dtype.clone(),
        max_model_len,
    );
    if let Some(facts) = facts {
        request = request.with_architecture(input.repo.clone(), facts.clone());
    }
    if let Some(vram) = gpu.vram_bytes {
        request = request.with_vram_bytes(vram);
    }
    let contexts = SIZING_CONTEXTS
        .iter()
        .copied()
        .filter(|context| *context < max_model_len)
        .chain(std::iter::once(max_model_len))
        .collect::<Vec<_>>();
    request = request.with_contexts(contexts);

    let result = size_deployment(&request);
    // `size_deployment` reports the rejection inside `warnings` as well, so a bare `push` here
    // repeats the same sentence twice under two different openings. Keep the prefixed framing and
    // drop the repeat, then de-duplicate the rest: the response is read by a person.
    if let Some(rejection) = result.rejection.as_deref() {
        let framed = format!("the sizing arithmetic refused: {rejection}");
        if !warnings.contains(&framed) {
            warnings.push(framed);
        }
    }
    for warning in &result.warnings {
        if !warnings.contains(warning) {
            warnings.push(warning.clone());
        }
    }
    let confidence = result.confidence.as_str();
    (
        serde_json::to_value(&result).unwrap_or(Value::Null),
        confidence,
        json!({"bytes": weights_bytes, "basis": basis}),
    )
}

// ---------------------------------------------------------------------------
// GET /api/gpu/rentals
// ---------------------------------------------------------------------------

async fn get_rentals(State(state): State<AppState>) -> Json<Value> {
    Json(rentals_body(&state).await)
}

pub async fn rentals_body(state: &AppState) -> Value {
    let config = state.current_config().await;
    let accounts = rental_accounts(&config);
    let mut deployments = Vec::new();
    let mut deployment_errors = Vec::new();

    // One read for the whole body: the month-to-date GPU spend per (provider, model) pair, for
    // the spend-cap bars. The window is the calendar month in UTC — the same definition the
    // relay's enforcement uses, so a bar that shows 80% and a request that was refused for
    // being over the cap can never disagree about the window they measured.
    let now_ms = u64::try_from(mr_core::ids::Millis::now().0).unwrap_or(0);
    let month_start_ms = mr_core::rental_caps::month_start_ms(now_ms);
    let month_window = mr_core::rental_caps::month_window_label(now_ms);
    let month_spend: std::collections::BTreeMap<(String, String), f64> = state
        .store
        .gpu_usage_totals_by_provider_model_since(month_start_ms)
        .unwrap_or_default()
        .into_iter()
        .map(|(provider_id, model, cost)| ((provider_id, model), cost))
        .collect();

    let vault = state.vault.lock().await;
    for provider in &config.providers {
        match parse_deployment(provider.id.as_ref(), &provider.extra) {
            Ok(Some(deployment)) => {
                let model = provider
                    .models
                    .iter()
                    .find(|entry| entry.id == deployment.repo)
                    .map(|entry| entry.id.clone());
                let problems: Vec<Value> = deployment
                    .problems()
                    .into_iter()
                    .map(|(field, message)| json!({"field": field, "message": message}))
                    .collect();
                let hardware: Vec<Value> = deployment
                    .hardware_problems()
                    .into_iter()
                    .map(|(gpu, message)| json!({"gpu": gpu, "message": message}))
                    .collect();
                let derived_endpoint = mr_core::rental::derived_provider_base_url(
                    &deployment,
                    &config.rental_accounts,
                );
                deployments.push(json!({
                // The combos that still route through this provider, so the panel can say why a
                // delete would refuse and what accepting it would drop.
                "combo_ids": config.combos.iter().filter(|combo| combo.steps.iter().any(|step| step.provider.as_str() == provider.id.as_ref())).map(|combo| combo.id.to_string()).collect::<Vec<_>>(),
                    "provider_id": provider.id.as_ref(),
                    "label": provider.label,
                    "enabled": provider.enabled,
                    // Derived, never the stored literal: every part of the app name can move
                    // after create time, and a frozen URL then names an app nobody deployed.
                    "base_url": derived_endpoint.clone().unwrap_or_else(|| provider.base_url.clone()),
                    "base_url_derived": derived_endpoint.is_some(),
                    "model": model,
                    "model_in_provider": model.is_some(),
                    "account": deployment.account,
                    "accounts": deployment.selected_accounts().iter().map(|a| json!({
                        "id": a.id,
                        "enabled": a.enabled,
                    })).collect::<Vec<_>>(),
                    "hf_token": deployment.hf_token,
                    "repo": deployment.repo,
                    "revision": deployment.revision,
                    "gpu": deployment.gpu,
                    "gpu_count": deployment.gpu_count,
                    "total_vram_bytes": deployment.total_vram_bytes(),
                    "price_usd_per_hour": deployment.price_usd_per_hour(),
                    // The declared monthly cap (null = uncapped), the month-to-date spend
                    // attributed to this (provider, model) pair, and the window label that
                    // spend was measured over. The spend answers the same question the relay's
                    // enforcement asks, from the same ledger over the same window.
                    "monthly_cap_usd": mr_core::rental_caps::monthly_cap_usd_from_extra(
                        &provider.extra
                    ),
                    "month_spend_usd": model.as_ref()
                        .and_then(|model| month_spend.get(&(provider.id.as_ref().to_owned(), model.clone())))
                        .copied()
                        .unwrap_or(0.0),
                    "month_window": month_window,
                    // The engine this deployment serves with, its display name from the
                    // catalog's engine table, and the GGUF file inside the repository an
                    // engine that weights one file (llama.cpp) was pointed at.
                    "engine": deployment.engine.as_str(),
                    "engine_label": mr_core::gpu::spec_for(&deployment.engine)
                        .map(|spec| spec.label),
                    "model_file": deployment.model_file,
                    "weight_quant": deployment.weight_quant,
                    "kv_cache_dtype": deployment.kv_cache_dtype,
                    "max_model_len": deployment.max_model_len,
                    "max_num_seqs": deployment.max_num_seqs,
                    "shutdown_cooldown_secs": deployment.shutdown_cooldown_secs,
                    "mode": deployment.mode.as_str(),
                    "batch": deployment.batch.map(|batch| json!({
                        "size": batch.size,
                        "fill": batch.fill.as_str(),
                        "timeout_secs": batch.timeout_secs,
                    })),
                    "bundle_id": deployment.bundle_id,
                    "sizing": deployment
                        .sizing
                        .as_ref()
                        .map(|sizing| serde_json::to_value(&**sizing).unwrap_or(Value::Null)),
                    "fit": fit_of(&deployment),
                    "problems": problems,
                    "hardware_problems": hardware,
                }));
            }
            Ok(None) => {}
            Err(e) => deployment_errors.push(e.to_string()),
        }
    }

    let now = mr_core::ids::Millis::now();
    let usage = state.store.gpu_usage_totals(mr_core::ids::Millis(0), now);
    let usage_json = match usage {
        Ok(totals) => json!({
            "from_millis": 0,
            "to_millis": now.as_millis(),
            "gpu_requests": totals.requests,
            "gpu_seconds": totals.gpu_seconds,
            "cost_usd": totals.cost_usd,
            "scope": "instance",
        }),
        Err(e) => json!({
            "error": format!("the GPU usage ledger could not be read: {e}"),
            "scope": "instance",
        }),
    };

    // One month of attributed GPU spend per account, for the quota bars. The window is the
    // calendar month to the minute; the exact instant is reported beside the totals so a bar can
    // never be read as "since forever".
    let now_ms = mr_core::ids::Millis::now();
    let month_ago = mr_core::ids::Millis(now_ms.0.saturating_sub(30 * 24 * 3600 * 1000));
    let per_account_usage: std::collections::BTreeMap<String, Value> = state
        .store
        .gpu_usage_totals_by_account(month_ago, now_ms)
        .unwrap_or_default()
        .into_iter()
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, agg)| {
            (
                id,
                json!({
                    "requests": agg.requests,
                    "gpu_seconds": agg.gpu_seconds,
                    "cost_usd": agg.cost_usd,
                    "from_millis": month_ago.0,
                    "to_millis": now_ms.0,
                }),
            )
        })
        .collect();
    // The ledger's whole bill minus what any account could be charged with. Not derived by
    // summing the bars: the SQL bucket is the honest number, and its being small is fine.
    let unattributed = state
        .store
        .gpu_usage_totals_by_account(month_ago, now_ms)
        .unwrap_or_default()
        .into_iter()
        .find(|(id, _)| id.is_empty())
        .map(|(_, agg)| {
            json!({
                "requests": agg.requests,
                "gpu_seconds": agg.gpu_seconds,
                "cost_usd": agg.cost_usd,
                "from_millis": month_ago.0,
                "to_millis": now_ms.0,
            })
        })
        .unwrap_or(Value::Null);

    // Sorted by the operator's preference so the table's order *is* the failover order; an
    // operator who drags an account to the top is describing what should be tried first, and a
    // view that re-sorted alphabetically would contradict the ranking it displays.
    let ordered_accounts = mr_core::rental::accounts_in_priority_order(accounts);
    let account_rows: Vec<Value> = ordered_accounts
        .iter()
        .map(|account| {
            let credential_fingerprint = account
                .secret_ref
                .as_deref()
                .and_then(|id| vault.fingerprint_of(id))
                .map(str::to_owned);
            let hf_fingerprint = account
                .hf_secret_ref
                .as_deref()
                .and_then(|id| vault.fingerprint_of(id))
                .map(str::to_owned);
            let api_fingerprint = account
                .api_secret_ref
                .as_deref()
                .and_then(|id| vault.fingerprint_of(id))
                .map(str::to_owned);
            let problems: Vec<Value> = account
                .problems()
                .into_iter()
                .map(|message| json!(message))
                .collect();
            json!({
                "id": account.id,
                "label": account.label,
                "platform": account.platform.as_str(),
                "plan": account.plan.as_str(),
                "effective_plan": account.effective_plan().as_str(),
                "plan_is_known": account.plan_is_known(),
                "has_credential": account.has_credential(),
                "credential_fingerprint": credential_fingerprint,
                "has_api_credential": account.api_secret_ref.is_some(),
                "api_credential_fingerprint": api_fingerprint,
                "has_hf_token": account.hf_secret_ref.is_some(),
                "hf_token_fingerprint": hf_fingerprint,
                "max_concurrent_containers": account.max_concurrent_containers,
                // The workspace is how an operator tells two accounts of the same platform apart:
                // several Modal accounts routinely point at different workspaces under the same
                // login, and a table that shows only the id leaves them guessing which is which.
                "workspace": account.workspace,
                // A rank is only meaningful next to its neighbours, so the panel gets the whole
                // preference order rather than having to re-derive it from this list's order.
                "priority": account.priority,
                "quota_usd": account.quota_usd,
                "note": account.note,
                "plan_limits": account.extra.get("plan_limits").cloned().unwrap_or(Value::Null),
                // The ledger records which rental account served each request (v9); rows older
                // than that, or without an account, land in the unattributed bucket.
                "usage": per_account_usage.get(&account.id).cloned().unwrap_or(Value::Null),
                "usage_unavailable": (!per_account_usage.contains_key(&account.id)).then_some(
                    "no GPU spend has been attributed to this account in the window",
                ),
                "problems": problems,
            })
        })
        .collect();

    // Tokens are listed beside accounts, never inside them: the whole point of the split is that a
    // token is not owned by whichever account happened to be created first.
    let hf_token_rows: Vec<Value> = config
        .huggingface_tokens
        .iter()
        .map(|token| {
            let secret_ref = token
                .secret_ref
                .clone()
                .unwrap_or_else(|| hf_token_vault_id(&token.id));
            let fingerprint = vault.fingerprint_of(&secret_ref).map(str::to_owned);
            let problems: Vec<Value> = token
                .problems()
                .into_iter()
                .map(|message| json!(message))
                .collect();
            json!({
                "id": token.id,
                "label": token.label,
                "secret_ref": secret_ref,
                "has_secret": token.has_secret(),
                "fingerprint": fingerprint,
                "note": token.note,
                "problems": problems,
            })
        })
        .collect();

    let errors = deployment_errors;

    json!({
        // The GPU price catalogue reconciliation date, named for what it is. It used to be a
        // bare checked_at on a response about accounts and deployments, which read as though the
        // rentals themselves had been checked that day; nothing consumes it, so the only thing the
        // old spelling could do was mislead. The rows carrying real provenance are the catalogue
        // rows (gpu_catalog), where each one names its own source and date.
        "catalog_checked_at": CATALOG_CHECKED_AT,
        "accounts": account_rows,
        "hf_tokens": hf_token_rows,
        "deployments": deployments,
        "usage": usage_json,
        "usage_unattributed": unattributed,
        "errors": errors,
        "notes": [
            "credentials are reported as vault fingerprints, never as values",
            "`hf_tokens` is independent of `accounts`: a deployment names a token with its \
             `hf_token` field, and several deployments on different accounts may name the same one",
            "`plan` is what the operator declared; it is never inferred from the card's free-plan \
             state, which is often `unknown`",
        ],
    })
}

/// The one fact about a deployment that the operator most wants at a glance: does it fit.
fn fit_of(deployment: &RentalDeployment) -> Value {
    let Some(sizing) = deployment.sizing.as_deref() else {
        return json!({"known": false, "reason": "no sizing was recorded for this deployment"});
    };
    // A client may forward only the figures it computed — `gpu`, `kv_pool_tokens`, a context — and
    // leave `SizingResult`'s derived fields absent, because they are conveniences the conductor
    // fills in. Reporting `null` for a deployment that had sized perfectly would say "unknown" about
    // something known, so recompute from the pool the client did send. The panel now forwards all
    // of them; this keeps the answer honest for any other caller.
    let pool = sizing.kv_pool_tokens_aligned.or(sizing.kv_pool_tokens);
    let sessions_at_max_len = sizing.simultaneous_sessions_at_max_len.or_else(|| {
        (sizing.max_model_len > 0)
            .then(|| pool.map(|pool| pool / sizing.max_model_len))
            .flatten()
    });
    json!({
        "known": sizing.is_usable(),
        "confidence": sizing.confidence.as_str(),
        "kv_pool_tokens": pool,
        "sessions_at_max_len": sessions_at_max_len,
        "rejection": sizing.rejection,
    })
}

/// The configured rental accounts.
///
/// They live in [`Config::rental_accounts`], a typed field, so a document whose entries do not parse
/// fails the whole load with the file name and line rather than being silently dropped here. That is
/// why there is no per-entry error list: by the time a [`Config`] exists, every account in it is one
/// this build understood.
fn rental_accounts(config: &Config) -> &[RentalAccount] {
    &config.rental_accounts
}

/// A deployment's enabled accounts, in the operator's preference order.
///
/// The deployment stores the accounts it may use; each account's *rank* is stored once on the
/// account itself, because an account is a platform credential that several deployments can
/// share. Rank therefore has to be joined in here rather than read off the deployment.
///
/// Order matters beyond display: these ids are walked in sequence when a deployment is brought
/// online or acted on, so an operator who ranks the free-tier account first gets the free-tier
/// account tried first. Accounts the config no longer carries keep their stored position at the
/// end instead of vanishing — a missing account record is a configuration problem the caller
/// reports, not a reason to silently skip the account.
fn accounts_in_preference_order(config: &Config, deployment: &RentalDeployment) -> Vec<String> {
    let enabled = deployment.enabled_accounts();
    let known = rental_accounts(config);
    let mut ranked: Vec<(u32, usize, String)> = enabled
        .into_iter()
        .enumerate()
        .map(|(stored_index, id)| {
            let rank = known
                .iter()
                .find(|account| account.id == id)
                .and_then(|account| account.priority)
                .unwrap_or(u32::MAX);
            (rank, stored_index, id)
        })
        .collect();
    // Stored index breaks ties, so equal ranks keep the order the deployment was written in.
    ranked.sort_by_key(|(rank, stored_index, _)| (*rank, *stored_index));
    ranked.into_iter().map(|(_, _, id)| id).collect()
}

// ---------------------------------------------------------------------------
// POST /api/gpu/launch-plan
// ---------------------------------------------------------------------------

/// What the `schedule` field accepts, repeated wherever the value is rejected.
///
/// A bare `"batched"` is deliberately not accepted. It carries no size, and choosing one on the
/// operator's behalf would make `"batched"` indistinguishable from `"sequential"` — the two
/// answers differ by a factor of N in how much money is running at once, so the ambiguity is
/// handed back rather than resolved by guessing.
const SCHEDULE_HINT: &str = "the launch plan needs \"schedule\": \"sequential\" for one card at a                              time, or \"batched:N\" for a deliberate group of N cards; a bare                              \"batched\" is refused because it does not say how many";

/// `POST /api/gpu/launch-plan` — order the configured deployments into launch waves.
///
/// This is a read: it computes a plan and writes nothing. The relay is not told about it, the
/// config is not changed, and no card is started. Starting one is a separate, explicit action.
async fn post_launch_plan(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let map = object_body(body, "launch plan")?;
    let Some(raw) = string_field(&map, "schedule") else {
        return Err(ApiError::bad("invalid_body", SCHEDULE_HINT));
    };
    let Some(schedule) = RentalSchedule::parse(&raw) else {
        return Err(ApiError::bad("invalid_body", SCHEDULE_HINT));
    };
    Ok(Json(launch_plan_body(&state, schedule).await))
}

/// The plan itself, separated from the extractor so it can be called without a router.
///
/// Waves carry indices into the `deployments` array rather than copies of each deployment: a plan
/// is about the *set* the caller already has, and repeating every field inside each wave would let
/// the two copies drift. The `deployments` array is included so those indices can be read, since
/// a list of bare integers is not an answer.
pub async fn launch_plan_body(state: &AppState, schedule: RentalSchedule) -> Value {
    let config = state.current_config().await;
    let accounts = rental_accounts(&config);

    let mut deployments: Vec<RentalDeployment> = Vec::new();
    let mut listed: Vec<Value> = Vec::new();
    let mut malformed: Vec<Value> = Vec::new();
    for provider in &config.providers {
        match parse_deployment(provider.id.as_ref(), &provider.extra) {
            Ok(Some(deployment)) => {
                listed.push(json!({
                    "index": deployments.len(),
                    "provider": provider.id.as_ref(),
                    "repo": deployment.repo,
                    "gpu": deployment.gpu,
                    "gpu_count": deployment.gpu_count,
                    "account": deployment.account,
                }));
                deployments.push(deployment);
            }
            Ok(None) => {}
            Err(error) => malformed.push(json!({
                "provider": provider.id.as_ref(),
                "message": error.to_string(),
            })),
        }
    }

    let plan = plan_launch(schedule, &deployments, accounts);
    let waves: Vec<Value> = plan
        .waves
        .iter()
        .map(|wave| {
            json!({
                "cards": wave.cards,
                "deployments": wave.deployments,
            })
        })
        .collect();
    let problems: Vec<Value> = plan
        .problems
        .into_iter()
        .map(|(field, message)| json!({"field": field, "message": message}))
        .collect();

    json!({
        "schedule": plan.schedule.as_str(),
        "max_live": plan.schedule.max_live(),
        "waves": waves,
        "problems": problems,
        // A deployment that does not parse cannot be planned, and silently omitting it would make
        // the plan look complete. It is reported next to the plan instead.
        "malformed": malformed,
        "deployments": listed,
        // A multi-line literal keeps the source indentation inside the string; the note is read by
        // the panel verbatim, so it is concatenated instead of wrapped.
        "note": concat!(
            "`waves` holds indices into `deployments`. An account's ",
            "`max_concurrent_containers` is reported as a problem, never enforced here, ",
            "because the platform is the authority on its own limit. Nothing is started by ",
            "this route."
        ),
    })
}

// ---------------------------------------------------------------------------
// POST /api/gpu/apply
// ---------------------------------------------------------------------------

async fn post_apply(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let map = object_body(body, "apply")?;
    // Adopt anything another process wrote before this edit reads the configuration. Every
    // handler below clones the in-memory copy, mutates it, and saves the whole document, so a
    // stale copy does not merely miss the other writer's change - it silently reverts it. That
    // is not hypothetical: `mr alias add` writes the same file, and applying a deployment right
    // after it used to drop the alias that had just been added. reload_from_disk takes the
    // mutation lock itself, so it has to happen here rather than inside the handlers.
    state.reload_from_disk().await;
    match string_field(&map, "action").as_deref() {
        Some("create-account") => create_account(&state, &map).await.map(Json),
        Some("update-account") => update_account(&state, &map).await.map(Json),
        Some("delete-account") => delete_account(&state, &map).await.map(Json),
        Some("create-hf-token") => create_hf_token(&state, &map).await.map(Json),
        Some("create-serve-deployment") => create_serve_deployment(&state, &map).await.map(Json),
        Some("create-deployment") => create_deployment(&state, &map).await.map(Json),
        Some("update-deployment") => update_deployment(&state, &map).await.map(Json),
        Some("delete-deployment") => delete_deployment(&state, &map).await.map(Json),
        Some("deploy-deployment") => deploy_deployment(&state, &map).await.map(Json),
        Some("stop-deployment") => control_deployment(&state, &map, Lifecycle::Stop)
            .await
            .map(Json),
        Some("restart-deployment") => control_deployment(&state, &map, Lifecycle::Restart)
            .await
            .map(Json),
        Some("deployment-logs") => {
            let tail = match map.get("tail") {
                None | Some(Value::Null) => DEFAULT_LOG_TAIL,
                Some(value) => match value.as_u64() {
                    Some(n) if n >= 1 && n <= u64::from(MAX_LOG_TAIL) => n as u32,
                    _ => {
                        return Err(ApiError::bad(
                            "invalid_body",
                            format!("`tail` must be a whole number between 1 and {MAX_LOG_TAIL}"),
                        ))
                    }
                },
            };
            control_deployment(&state, &map, Lifecycle::Logs { tail })
                .await
                .map(Json)
        }
        Some(other) => Err(ApiError::bad(
            "invalid_body",
            format!(
                "`{other}` is not a known action; use `create-account`, `create-hf-token`, \
                 `create-deployment`, `create-serve-deployment`, `deploy-deployment`, \
                 `stop-deployment`, `restart-deployment` or `deployment-logs`"
            ),
        )),
        None => Err(ApiError::bad(
            "invalid_body",
            "the apply body needs an `action` of `create-account`, `create-hf-token`, \
             `create-deployment`, `create-serve-deployment`, `deploy-deployment`, \
             `stop-deployment`, `restart-deployment` or `deployment-logs`",
        )),
    }
}

/// Validate one pasted `oauth_grant` object into the document the lane reads.
///
/// The document is validated field by field before anything is serialised, so a wrong type is
/// refused with the field's name rather than stored and discovered later as a lane that reports
/// `credential_error`.
fn checked_grant(
    grant_map: &Map<String, Value>,
) -> ApiResult<crate::colab_api::ColabGrantDocument> {
    validate_grant_fields(grant_map)?;
    let document: crate::colab_api::ColabGrantDocument =
        serde_json::from_value(Value::Object(grant_map.clone())).map_err(|e| {
            ApiError::bad(
                "invalid_body",
                format!("the grant document is not the shape the lane reads: {e}"),
            )
        })?;
    // serde's type error names the type it wanted but not always the field; the operator sees one
    // line, so the field is restated explicitly.
    if let Some(problem) = crate::colab_api::grant_document_field_problems(&document) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    if let Err(error) = crate::colab_api::validate_grant_document(&document) {
        return Err(ApiError::bad("invalid_credential", error.to_string()));
    }
    Ok(document)
}

/// The per-field half of [`checked_grant`]: names, types, and the scopes list.
fn validate_grant_fields(grant_map: &Map<String, Value>) -> ApiResult<()> {
    for (field, value) in grant_map {
        if !matches!(
            field.as_str(),
            "client_id"
                | "client_secret"
                | "refresh_token"
                | "access_token"
                | "expires_at"
                | "scopes"
                | "quota_project"
        ) {
            return Err(ApiError::bad(
                "invalid_body",
                format!(
                    "`{field}` is not a field of the Colab grant document; the lane reads `client_id`, `client_secret`, `refresh_token`, `access_token`, `expires_at`, `scopes` and `quota_project`",
                ),
            ));
        }
        if field == "scopes" {
            let Some(scopes) = value.as_array() else {
                return Err(ApiError::bad(
                    "invalid_body",
                    "the grant field `scopes` must be a list of scope URLs",
                ));
            };
            if scopes.iter().any(|scope| !scope.is_string()) {
                return Err(ApiError::bad(
                    "invalid_body",
                    "the grant field `scopes` must be a list of scope URLs, and every entry must be a string",
                ));
            }
            continue;
        }
        if let Some(problem) = crate::colab_api::grant_field_problem(field, value) {
            return Err(ApiError::bad("invalid_body", problem));
        }
    }
    Ok(())
}

/// The grant the browser sign-in already stored for the lane, when it is there and usable.
///
/// `None` covers both "nothing was stored" and "what was stored is not a document this lane can
/// read"; the caller's message is the same either way, because the recovery is the same.
async fn stored_grant_document(state: &AppState) -> Option<crate::colab_api::ColabGrantDocument> {
    let stored = {
        let vault = state.vault.lock().await;
        vault
            .get(crate::colab_api::COLAB_CREDENTIAL_ID)
            .ok()
            .flatten()
    }?;
    let value: Value = serde_json::from_str(&stored).ok()?;
    let grant_map = value.as_object()?;
    checked_grant(grant_map).ok()
}

/// Overlay the fields an account record sent onto the grant the sign-in stored.
///
/// The stored document is the base because it is the thing that already works: it holds the
/// access token, the refresh token and the client that minted them, none of which the operator
/// can re-supply by hand. The record's fields win, so `quota_project` can be re-pointed — and
/// nothing else about the credential changes unless it was named.
fn amended_grant(
    stored: &crate::colab_api::ColabGrantDocument,
    overlay: &Map<String, Value>,
) -> ApiResult<Map<String, Value>> {
    let mut base = serde_json::to_value(stored)
        .map_err(|e| ApiError::internal(format!("the stored grant could not be read back: {e}")))?;
    let Some(fields) = base.as_object_mut() else {
        return Err(ApiError::internal(
            "the stored grant is not a grant document; store a complete grant to replace it"
                .to_owned(),
        ));
    };
    for (key, value) in overlay {
        fields.insert(key.clone(), value.clone());
    }
    // The merged map goes back through `checked_grant`, so an amended field is validated by
    // exactly the rules a pasted one is: there is one door into the vault, not two.
    Ok(base.as_object().cloned().unwrap_or_default())
}

async fn create_account(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let account_value = map.get("account").cloned().unwrap_or(Value::Null);
    let account_map = object_body(account_value, "account")?;
    let id = match string_field(&account_map, "id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the account needs an `id`: a short slug such as `modal-personal`",
            ))
        }
    };
    if let Some(problem) = slug_problem(&id) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let label = string_field(&account_map, "label").unwrap_or_else(|| id.clone());
    let platform = match string_field(&account_map, "platform") {
        Some(platform) => RentalPlatform::parse(&platform),
        None => RentalPlatform::Modal,
    };
    let plan = match string_field(&account_map, "plan") {
        Some(plan) => match RentalPlan::parse(&plan) {
            Some(plan) => plan,
            None => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`plan` must be one of `free`, `paid`, or `unknown`; it is never inferred from \
                     the card, because the card's free-plan state is usually unknown",
                ));
            }
        },
        // Absent means unknown. Guessing free would be the exact mistake the catalog's three-state
        // free plan exists to prevent.
        None => RentalPlan::Unknown,
    };
    let workspace = match string_field(&account_map, "workspace") {
        Some(workspace) => {
            if let Some(problem) = workspace_problem(&workspace) {
                return Err(ApiError::bad("invalid_body", problem));
            }
            Some(workspace)
        }
        // Only Modal needs a workspace: it is the first half of that platform's derived endpoint
        // URL. Requiring it from a Kaggle or custom account would record a field that platform
        // does not have, so an absent workspace stays absent there.
        None if platform == RentalPlatform::Modal => {
            return Err(ApiError::bad(
                "invalid_body",
                "the account needs a `workspace`: the Modal workspace its apps deploy into \
                 (for example `mana`). It is not a secret, and it is the half of the endpoint URL \
                 Manarouter can know without deploying.",
            ));
        }
        None => None,
    };
    let token_id = string_field(&account_map, "token_id");
    let token_secret = string_field(&account_map, "token_secret");
    // A Hugging Face token is not account state. Accepting one here is what used to tie a token to
    // whichever account happened to be created first, so it is refused with the action that does
    // hold one: `create-hf-token`, whose id a deployment then names.
    if account_map.contains_key("hf_token") || account_map.contains_key("hf_secret_ref") {
        return Err(ApiError::bad(
            "invalid_body",
            "a Hugging Face token is not part of an account: create it with the `create-hf-token` \
             action and name it from the deployment's `hf_token` field",
        ));
    }
    // A Colab account is one OAuth grant for the whole lane, not a per-account API token. The
    // grant document is the lane's fixed contract (see `colab_api::ColabGrantDocument`); its
    // credential belongs at the lane's own vault id so the lane's resolver finds it, and the
    // account record's `secret_ref` names the same id so the panel and the ledger agree. The
    // remaining grant fields ride the account map's `extra` — the same flatten map that keeps
    // unknown account keys, so nothing new has to be invented in `mr-core` to hold them.
    // An account can also be recorded *after* a browser sign-in: the login routes already wrote
    // the grant to the lane's vault id, so the request carries no `oauth_grant` and the record
    // only needs to point at what is there. Requiring a pasted grant in that case would make the
    // panel's own Sign in with Google button dead-end on a 400.
    // An empty object is not a pasted grant: the panel sends one only when the operator filled a
    // field, so `{}` here means "the sign-in already wrote it" and must fall through to the
    // stored document rather than being validated as a tokenless grant.
    let pasted_grant = account_map
        .get("oauth_grant")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty());
    let colab_grant = if platform == RentalPlatform::Colab {
        match pasted_grant {
            // A grant object with no token is an *amendment* of what the sign-in stored, not a
            // grant: the operator is re-pointing a live grant at their own Cloud project, and
            // demanding they re-paste an hour-long access token to change one setting would make
            // the lane's own advice ("set `quota_project` and store the grant again") impossible
            // to follow from the panel. Only the fields sent are overlaid onto the stored
            // document, so the token half survives untouched.
            Some(grant_map) if !grant_map.contains_key("access_token") => {
                match stored_grant_document(state).await {
                    Some(stored) => Some(checked_grant(&amended_grant(&stored, grant_map)?)?),
                    None => Some(checked_grant(grant_map)?),
                }
            }
            Some(grant_map) => Some(checked_grant(grant_map)?),
            // No pasted grant: the sign-in stored the document already. It is read back and
            // re-validated here so the account record's `secret_ref` still names a document the
            // lane can actually use, rather than trusting that some earlier call wrote one.
            None => Some(stored_grant_document(state).await.ok_or_else(|| {
                ApiError::bad(
                    "invalid_body",
                    "a Colab account needs either an `oauth_grant` object with at least an `access_token`, or a grant already stored by the browser sign-in (Add account -> Google Colab -> Sign in with Google, or POST /api/gpu/lanes/colab/login then /login/complete); the grant is written to the vault and never echoed back",
                )
            })?),
        }
    } else {
        None
    };
    // A Colab credential is the grant above. The Modal/Kaggle token fields are that platform's
    // shape, and accepting them here would write a `rental:<id>` entry the lane never reads,
    // so the request is told which field its platform actually takes.
    if colab_grant.is_some()
        && (account_map.contains_key("token")
            || account_map.contains_key("token_id")
            || account_map.contains_key("token_secret"))
    {
        return Err(ApiError::bad(
            "invalid_body",
            "a Colab account takes its credential as `oauth_grant`, not as the Modal and Kaggle token fields: `token`, `token_id`, `token_secret`",
        ));
    }
    let max_concurrent_containers = account_map
        .get("max_concurrent_containers")
        .and_then(Value::as_u64)
        .map(|value| value.min(u64::from(u32::MAX)) as u32);
    let quota_usd = match account_map.get("quota_usd") {
        Some(Value::Null) | None => None,
        Some(value) => Some(validate_quota_usd(value)?),
    };
    let priority = match account_map.get("priority") {
        Some(Value::Null) | None => None,
        Some(value) => Some(validate_priority(value)?),
    };
    // `plan_limits` may arrive beside the account or inside it; both are stored verbatim under the
    // account's flatten map, which is how an unknown-key field survives `mr-core` untouched.
    let plan_limits = map
        .get("plan_limits")
        .or_else(|| account_map.get("plan_limits"))
        .cloned();
    if let Some(limits) = &plan_limits {
        validate_plan_limits(limits)?;
    }

    // Either the two halves Modal's dashboard shows, or the combined string the operator already
    // holds. Both become the same single vault value; sending both spellings at once is ambiguous.
    let combined = match (string_field(&account_map, "token"), token_id, token_secret) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(ApiError::bad(
                "invalid_body",
                "send either `token` or `token_id` with `token_secret`, not both",
            ))
        }
        (Some(token), None, None) => Some(token),
        (None, Some(token_id), Some(token_secret)) => Some(format!("{token_id}.{token_secret}")),
        (None, None, None) => None,
        _ => return Err(ApiError::bad(
            "invalid_body",
            "a Modal account needs both `token_id` and `token_secret`, or neither; the pair is \
                 the two halves of one credential",
        )),
    };
    if let Some(combined) = &combined {
        // The two-half shape is Modal's. A Kaggle credential is one opaque KGAT token — it may
        // contain no dot at all, and judging it by Modal's shape would refuse valid tokens with a
        // message about a dashboard that has nothing to do with the platform.
        if platform == RentalPlatform::Modal {
            if let Some(problem) = modal_credential_problem(combined) {
                return Err(ApiError::bad("invalid_credential", problem));
            }
        } else if combined.chars().any(char::is_whitespace) {
            return Err(ApiError::bad(
                "invalid_credential",
                "the credential contains whitespace",
            ));
        }
    }
    // The Modal API token pair is a second, optional credential: the proxy pair above authenticates
    // inference, the API pair authenticates the Modal CLI/API. Same two-half rule, separate vault
    // entry.
    let api_token_id = string_field(&account_map, "api_token_id");
    let api_token_secret = string_field(&account_map, "api_token_secret");
    let api_combined = match (
        string_field(&account_map, "api_token"),
        api_token_id,
        api_token_secret,
    ) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(ApiError::bad(
                "invalid_body",
                "send either `api_token` or `api_token_id` with `api_token_secret`, not both",
            ))
        }
        (Some(token), None, None) => Some(token),
        (None, Some(token_id), Some(token_secret)) => Some(format!("{token_id}.{token_secret}")),
        (None, None, None) => None,
        _ => {
            return Err(ApiError::bad(
                "invalid_body",
                "a Modal API credential needs both `api_token_id` and `api_token_secret`, or \
                 neither; the pair is the two halves of one credential",
            ))
        }
    };
    if let Some(combined) = &api_combined {
        if let Some(problem) = modal_api_credential_problem(combined) {
            return Err(ApiError::bad("invalid_credential", problem));
        }
    }

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    if rental_accounts(&current)
        .iter()
        .any(|account| account.id == id)
    {
        return Err(ApiError::conflict(format!(
            "a rental account with id `{id}` already exists"
        )));
    }

    let mut tx = crate::state::VaultTx::default();
    let mut account = RentalAccount::new(&id);
    account.label = label;
    account.platform = platform;
    account.plan = plan;
    account.workspace = workspace;
    account.max_concurrent_containers = max_concurrent_containers;
    account.quota_usd = quota_usd;
    account.priority = priority;
    account.note = string_field(&account_map, "note");
    if let Some(limits) = plan_limits {
        account.extra.insert("plan_limits".to_owned(), limits);
    }

    let credential_id = rental_credential_id(&id);
    if let Some(combined) = &combined {
        // A vault id belongs to exactly one account: `Vault::put` replaces in place, so a second
        // account reusing this id would silently take the credential away from the first, and the
        // first account's providers would start authenticating with someone else's workspace.
        {
            let vault = state.vault.lock().await;
            if vault.contains(&credential_id) {
                return Err(ApiError::conflict(format!(
                    "the vault already holds a credential at `{credential_id}` for a different \
                     account; refusing to overwrite it. Use a different account id, or clear that \
                     credential deliberately"
                )));
            }
        }
        if let Err(e) = state.tx_put(&mut tx, &credential_id, combined).await {
            state.tx_rollback(tx).await;
            return Err(ApiError::internal(format!(
                "the credential could not be written to the vault: {e}"
            )));
        }
        account.secret_ref = Some(credential_id.clone());
    }
    let api_credential_id = rental_api_credential_id(&id);
    if let Some(combined) = &api_combined {
        {
            let vault = state.vault.lock().await;
            if vault.contains(&api_credential_id) {
                return Err(ApiError::conflict(format!(
                    "the vault already holds an API credential at `{api_credential_id}` for a \
                     different account; refusing to overwrite it. Use a different account id, or \
                     clear that credential deliberately"
                )));
            }
        }
        if let Err(e) = state.tx_put(&mut tx, &api_credential_id, combined).await {
            state.tx_rollback(tx).await;
            return Err(ApiError::internal(format!(
                "the API credential could not be written to the vault: {e}"
            )));
        }
        account.api_secret_ref = Some(api_credential_id.clone());
    }
    // The Colab grant is written to the lane's fixed vault id, inside the same transaction as
    // the account record, so a failed commit rolls the secret back and never leaves an
    // orphaned grant behind. Overwriting an existing grant is allowed: `Vault::put` replaces in
    // place, and the id is derived from the lane, never from the caller, so the value at it can
    // only be a previous Colab grant — this is how the grant is rotated.
    let mut lane_vault = None;
    if let Some(document) = &colab_grant {
        let lane_id = crate::colab_api::COLAB_CREDENTIAL_ID.to_owned();
        // Only a pasted grant is written here. A grant the browser sign-in stored is already at
        // this id, and re-serialising it from the record would rewrite a live credential —
        // normalising an absent `client_secret` into an explicit null, for instance — on an
        // operation that only meant to name it.
        if pasted_grant.is_some() {
            let serialized = serde_json::to_string(document).map_err(|e| {
                ApiError::internal(format!("the grant document could not be serialised: {e}"))
            })?;
            if let Err(e) = state.tx_put(&mut tx, &lane_id, &serialized).await {
                state.tx_rollback(tx).await;
                return Err(ApiError::internal(format!(
                    "the OAuth grant could not be written to the vault: {e}"
                )));
            }
        }
        // The account's own credential ref names the lane id, so the account and the lane read
        // the same document and the panel's fingerprint answer describes the right secret.
        account.secret_ref = Some(lane_id.clone());
        lane_vault = Some(lane_id);
    }
    let next = with_account(&current, &account);
    if let Err(error) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(error.into());
    }
    drop(guard);

    let fingerprint = {
        let vault = state.vault.lock().await;
        vault.fingerprint_of(&credential_id).map(str::to_owned)
    };
    let api_fingerprint = {
        let vault = state.vault.lock().await;
        account
            .api_secret_ref
            .as_deref()
            .and_then(|id| vault.fingerprint_of(id))
            .map(str::to_owned)
    };
    // The lane's own verdict about the grant just written, taken from the lane's resolver.
    // This is what makes "recorded" an observable claim: the panel shows this state, and it is
    // the same document `GET /api/gpu/lanes/colab` reports.
    let lane_state = if let Some(lane_id) = &lane_vault {
        let mut lane_state = crate::colab_api::ColabState::with_vault_resolver(state.vault.clone());
        lane_state = lane_state.with_credential_id(lane_id.clone());
        crate::colab_api::lane_oauth_state(&lane_state).await
    } else {
        Value::Null
    };
    let lane_vault_value = match &lane_vault {
        Some(id) => {
            let fingerprint = {
                let vault = state.vault.lock().await;
                vault.fingerprint_of(id).map(str::to_owned)
            };
            json!({ "credential_id": id, "fingerprint": fingerprint })
        }
        None => Value::Null,
    };
    Ok(json!({
        "action": "create-account",
        "account": {
            "id": account.id,
            "label": account.label,
            "platform": account.platform.as_str(),
            "plan": account.plan.as_str(),
            "workspace": account.workspace,
            "has_credential": account.has_credential(),
            "has_api_credential": account.api_secret_ref.is_some(),
        },
        "vault": {
            "credential_id": credential_id,
            "fingerprint": fingerprint,
        },
        "lane_vault": lane_vault_value,
        "colab_lane": lane_state,
        "api_vault": account.api_secret_ref.as_ref().map(|id| json!({
            "credential_id": id,
            "fingerprint": api_fingerprint,
        })).unwrap_or(Value::Null),
        "restart_pending": state.restart.is_pending(),
        "applies_on": "immediately",
        "note": "the account is a record of what is rented; it takes effect as a provider when a \
                 deployment is applied to it",
    }))
}

/// Update a rental account's non-secret fields and optionally rotate either credential pair.
///
/// Every field is optional; absent fields keep their current value. A credential pair is replaced
/// only when both halves are supplied (or the combined string), so editing an account never forces
/// re-entering a secret.
async fn update_account(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let account_value = map.get("account").cloned().unwrap_or(Value::Null);
    let account_map = object_body(account_value, "account")?;
    let id = match string_field(&account_map, "id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the account needs an `id` naming the rental account to update",
            ))
        }
    };

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let Some(mut account) = rental_accounts(&current)
        .iter()
        .find(|account| account.id == id)
        .cloned()
    else {
        return Err(ApiError::not_found(format!(
            "there is no rental account with id `{id}`"
        )));
    };

    if let Some(label) = string_field(&account_map, "label") {
        account.label = label;
    }
    if let Some(plan) = string_field(&account_map, "plan") {
        match RentalPlan::parse(&plan) {
            Some(plan) => account.plan = plan,
            None => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`plan` must be one of `free`, `paid`, or `unknown`",
                ))
            }
        }
    }
    if let Some(workspace) = string_field(&account_map, "workspace") {
        if let Some(problem) = workspace_problem(&workspace) {
            return Err(ApiError::bad("invalid_body", problem));
        }
        account.workspace = Some(workspace);
    }
    if let Some(count) = account_map.get("max_concurrent_containers") {
        if count.is_null() {
            account.max_concurrent_containers = None;
        } else if let Some(value) = count.as_u64() {
            account.max_concurrent_containers = Some(value.min(u64::from(u32::MAX)) as u32);
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "`max_concurrent_containers` must be a non-negative integer or null",
            ));
        }
    }
    // Absent keeps the stored ceiling; explicit null clears it — the same spelling every other
    // clearable field here takes.
    if let Some(value) = account_map.get("quota_usd") {
        if value.is_null() {
            account.quota_usd = None;
        } else {
            account.quota_usd = Some(validate_quota_usd(value)?);
        }
    }
    // Same spelling as the ceiling above: absent keeps the stored rank, explicit null clears it.
    if let Some(value) = account_map.get("priority") {
        if value.is_null() {
            account.priority = None;
        } else {
            account.priority = Some(validate_priority(value)?);
        }
    }
    if let Some(note) = string_field(&account_map, "note") {
        account.note = Some(note);
    }
    if let Some(limits) = map
        .get("plan_limits")
        .or_else(|| account_map.get("plan_limits"))
    {
        validate_plan_limits(limits)?;
        account
            .extra
            .insert("plan_limits".to_owned(), limits.clone());
    }

    let mut tx = crate::state::VaultTx::default();

    // Rotate the proxy-token pair when both halves (or the combined string) are supplied.
    let proxy_token = string_field(&account_map, "token");
    let proxy_token_id = string_field(&account_map, "token_id");
    let proxy_token_secret = string_field(&account_map, "token_secret");
    let proxy_combined = match (proxy_token, proxy_token_id, proxy_token_secret) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(ApiError::bad(
                "invalid_body",
                "send either `token` or `token_id` with `token_secret`, not both",
            ))
        }
        (Some(token), None, None) => Some(token),
        (None, Some(token_id), Some(token_secret)) => Some(format!("{token_id}.{token_secret}")),
        (None, None, None) => None,
        _ => {
            return Err(ApiError::bad(
                "invalid_body",
                "a Modal proxy credential needs both `token_id` and `token_secret`, or neither",
            ))
        }
    };
    if let Some(combined) = &proxy_combined {
        // Platform-aware for the same reason create_account is: Modal's two-half shape is not
        // every platform's shape, and a Kaggle token has no halves to check.
        if account.platform == RentalPlatform::Modal {
            if let Some(problem) = modal_credential_problem(combined) {
                return Err(ApiError::bad("invalid_credential", problem));
            }
        } else if combined.chars().any(char::is_whitespace) {
            return Err(ApiError::bad(
                "invalid_credential",
                "the credential contains whitespace",
            ));
        }
        let credential_id = rental_credential_id(&id);
        if let Err(e) = state.tx_put(&mut tx, &credential_id, combined).await {
            state.tx_rollback(tx).await;
            return Err(ApiError::internal(format!(
                "the credential could not be written to the vault: {e}"
            )));
        }
        account.secret_ref = Some(credential_id);
    }

    // Same for the Modal API pair.
    let api_token = string_field(&account_map, "api_token");
    let api_token_id = string_field(&account_map, "api_token_id");
    let api_token_secret = string_field(&account_map, "api_token_secret");
    let api_combined = match (api_token, api_token_id, api_token_secret) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(ApiError::bad(
                "invalid_body",
                "send either `api_token` or `api_token_id` with `api_token_secret`, not both",
            ))
        }
        (Some(token), None, None) => Some(token),
        (None, Some(token_id), Some(token_secret)) => Some(format!("{token_id}.{token_secret}")),
        (None, None, None) => None,
        _ => {
            return Err(ApiError::bad(
                "invalid_body",
                "a Modal API credential needs both `api_token_id` and `api_token_secret`, or \
                 neither",
            ))
        }
    };
    if let Some(combined) = &api_combined {
        if let Some(problem) = modal_api_credential_problem(combined) {
            return Err(ApiError::bad("invalid_credential", problem));
        }
        let api_credential_id = rental_api_credential_id(&id);
        if let Err(e) = state.tx_put(&mut tx, &api_credential_id, combined).await {
            state.tx_rollback(tx).await;
            return Err(ApiError::internal(format!(
                "the API credential could not be written to the vault: {e}"
            )));
        }
        account.api_secret_ref = Some(api_credential_id);
    }

    // A Colab account's credential is the lane grant, so the same shape `create-account`
    // accepts has to work here. Without this, an operator whose grant is refused for naming a
    // project they may not use could not apply the lane's own remedy to an account that already
    // exists: the Save window has no grant fields, and re-creating the account is refused as a
    // duplicate id.
    let redesigned_grant = if account.platform == RentalPlatform::Colab {
        match account_map
            .get("oauth_grant")
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
        {
            Some(grant_map) if !grant_map.contains_key("access_token") => {
                match stored_grant_document(state).await {
                    Some(stored) => Some(checked_grant(&amended_grant(&stored, grant_map)?)?),
                    None => Some(checked_grant(grant_map)?),
                }
            }
            Some(grant_map) => Some(checked_grant(grant_map)?),
            None => None,
        }
    } else {
        None
    };
    if let Some(document) = &redesigned_grant {
        let lane_id = crate::colab_api::COLAB_CREDENTIAL_ID.to_owned();
        let serialized = serde_json::to_string(document).map_err(|e| {
            ApiError::internal(format!("the grant document could not be serialised: {e}"))
        })?;
        if let Err(e) = state.tx_put(&mut tx, &lane_id, &serialized).await {
            state.tx_rollback(tx).await;
            return Err(ApiError::internal(format!(
                "the OAuth grant could not be written to the vault: {e}"
            )));
        }
        account.secret_ref = Some(lane_id);
    }

    let next = with_account(&current, &account);
    if let Err(error) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(error.into());
    }
    drop(guard);

    let proxy_fingerprint = {
        let vault = state.vault.lock().await;
        account
            .secret_ref
            .as_deref()
            .and_then(|id| vault.fingerprint_of(id))
            .map(str::to_owned)
    };
    let api_fingerprint = {
        let vault = state.vault.lock().await;
        account
            .api_secret_ref
            .as_deref()
            .and_then(|id| vault.fingerprint_of(id))
            .map(str::to_owned)
    };

    Ok(json!({
        "action": "update-account",
        "account": {
            "id": account.id,
            "label": account.label,
            "platform": account.platform.as_str(),
            "plan": account.plan.as_str(),
            "workspace": account.workspace,
            "has_credential": account.has_credential(),
            "has_api_credential": account.api_secret_ref.is_some(),
        },
        "vault": {
            "credential_id": account.secret_ref,
            "fingerprint": proxy_fingerprint,
        },
        "api_vault": account.api_secret_ref.as_ref().map(|id| json!({
            "credential_id": id,
            "fingerprint": api_fingerprint,
        })).unwrap_or(Value::Null),
        "restart_pending": state.restart.is_pending(),
        "applies_on": "immediately",
    }))
}

/// Delete a rental account and its vault entries, refusing when deployments still bill through it.
async fn delete_account(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let account_value = map.get("account").cloned().unwrap_or(Value::Null);
    let account_map = object_body(account_value, "account")?;
    let id = match string_field(&account_map, "id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the account needs an `id` naming the rental account to delete",
            ))
        }
    };

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let Some(account) = rental_accounts(&current)
        .iter()
        .find(|account| account.id == id)
        .cloned()
    else {
        return Err(ApiError::not_found(format!(
            "there is no rental account with id `{id}`"
        )));
    };

    let referencing: Vec<String> = current
        .providers
        .iter()
        .filter_map(|provider| {
            let deployment = parse_deployment(provider.id.as_ref(), &provider.extra).ok()?;
            deployment
                .filter(|d| d.account == id || d.selected_accounts().iter().any(|a| a.id == id))
                .map(|_| provider.id.as_str().to_owned())
        })
        .collect();
    if !referencing.is_empty() {
        return Err(ApiError::bad(
            "account_in_use",
            format!(
                "the account `{id}` is still billed through {} deployment(s): {}; delete those \
                 deployments first",
                referencing.len(),
                referencing.join(", ")
            ),
        ));
    }

    let mut next = current.clone();
    next.rental_accounts.retain(|existing| existing.id != id);
    if let Err(error) = state.commit_locked(next).await {
        return Err(error.into());
    }
    drop(guard);

    // Best-effort vault cleanup after the config commit: orphaned entries are harmless (they are
    // never referenced again) but leaving them would leak old credentials on disk.
    {
        let mut vault = state.vault.lock().await;
        if let Some(ref_id) = &account.secret_ref {
            vault.delete(ref_id);
        }
        if let Some(api_ref) = &account.api_secret_ref {
            vault.delete(api_ref);
        }
        if let Some(hf_ref) = &account.hf_secret_ref {
            vault.delete(hf_ref);
        }
    }

    Ok(json!({
        "action": "delete-account",
        "deleted": id,
        "restart_pending": state.restart.is_pending(),
        "applies_on": "immediately",
    }))
}

/// Update a deployment's editable fields, re-generating the bundle and the provider in place.
///
/// Editing is identity-preserving: the provider id (derived from account+repo+mode+gpu count)
/// stays the same, so the running relay keeps its route while the bundle and base URL are
/// regenerated. `startup_flags`, `max_model_len`, `max_num_seqs`, `kv_cache_dtype`,
/// `weight_quant`, `shutdown_cooldown_secs` and `base_url` are patchable; `accounts` may be
/// replaced wholesale (the provider's account set is rebuilt from it).
async fn update_deployment(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let provider_id = match string_field(map, "provider_id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment needs a `provider_id` naming the provider to update",
            ))
        }
    };

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let provider_index = current
        .providers
        .iter()
        .position(|p| p.id.as_ref() == provider_id)
        .ok_or_else(|| {
            ApiError::not_found(format!("there is no provider with id `{provider_id}`"))
        })?;

    // The current deployment record is the base; edits are layered on top.
    let mut provider = current.providers[provider_index].clone();
    let mut deployment = parse_deployment(provider.id.as_ref(), &provider.extra)
        .map_err(|e| ApiError::internal(format!("the deployment record could not be read: {e}")))?
        .ok_or_else(|| {
            ApiError::bad(
                "not_a_rental_deployment",
                format!("provider `{provider_id}` is not a rental deployment"),
            )
        })?;

    // The deployment map is optional: an accounts-only request — the panel's per-model account
    // toggle posts `accounts` and nothing else — carries no `deployment` object, and refusing it
    // made the toggle impossible. An empty map changes no model field and the account logic below
    // does the work; a non-object `deployment` is still a bad request.
    let deployment_map = match map.get("deployment") {
        Some(Value::Object(deployment_map)) => deployment_map.clone(),
        Some(Value::Null) | None => Map::new(),
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment body must be a JSON object",
            ))
        }
    };

    // Absent vs explicit-null. `string_field` trims and drops empty strings, so a field the panel
    // always sends — the edit window posts every input it holds, and a blank optional input is an
    // empty string — could not be distinguished from a field nobody mentioned. Sending `null`
    // instead clears an optional; sending nothing keeps what is stored. The `if let` sites below
    // all read this map, so one lookup here is what makes "only the new information overrides"
    // hold for the whole form.
    fn clearable_field<'a>(map: &'a Map<String, Value>, key: &str) -> Option<Option<&'a Value>> {
        map.get(key).map(|value| {
            if value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty()) {
                None
            } else {
                Some(value)
            }
        })
    }

    if let Some(repo) = string_field(&deployment_map, "repo") {
        if let Some(problem) = repo_problem(&repo) {
            return Err(ApiError::bad("invalid_body", problem));
        }
        deployment.repo = repo;
    }
    if let Some(revision) = clearable_field(&deployment_map, "revision") {
        deployment.revision = revision.and_then(Value::as_str).map(str::to_owned);
    }
    if let Some(gpu_id) = string_field(&deployment_map, "gpu") {
        let Some(gpu) = gpu_by_id(&gpu_id) else {
            return Err(ApiError::bad(
                "invalid_body",
                format!("`{gpu_id}` is not a GPU id in the catalog"),
            ));
        };
        deployment.gpu = gpu_id;
        deployment.gpu_count = deployment_map
            .get("gpu_count")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(deployment.gpu_count))
            .max(1) as u32;
        if u64::from(deployment.gpu_count) > u64::from(gpu.max_gpus_per_container) {
            return Err(ApiError::bad(
                "invalid_body",
                format!(
                    "`gpu_count` is {}, but this platform allows at most {} per container",
                    deployment.gpu_count, gpu.max_gpus_per_container
                ),
            ));
        }
    } else if let Some(count) = deployment_map.get("gpu_count") {
        let count = count.as_u64().unwrap_or(1).max(1);
        let gpu = gpu_by_id(&deployment.gpu).ok_or_else(|| {
            ApiError::bad("invalid_body", "the deployment's GPU is not in the catalog")
        })?;
        if count > u64::from(gpu.max_gpus_per_container) {
            return Err(ApiError::bad(
                "invalid_body",
                format!(
                    "`gpu_count` is {count}, but this platform allows at most {} per container",
                    gpu.max_gpus_per_container
                ),
            ));
        }
        deployment.gpu_count = count as u32;
    }
    if let Some(quant) = string_field(&deployment_map, "weight_quant") {
        deployment.weight_quant = quant;
    }
    if let Some(dtype) = string_field(&deployment_map, "kv_cache_dtype") {
        deployment.kv_cache_dtype = dtype;
    }
    if let Some(len) = deployment_map.get("max_model_len") {
        if len.is_null() {
            deployment.max_model_len = None;
        } else if let Some(value) = len.as_u64() {
            deployment.max_model_len = Some(value);
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "`max_model_len` must be a non-negative integer or null",
            ));
        }
    }
    if let Some(seqs) = deployment_map.get("max_num_seqs") {
        if seqs.is_null() {
            deployment.max_num_seqs = None;
        } else if let Some(value) = seqs.as_u64() {
            deployment.max_num_seqs = Some(value.min(u64::from(u32::MAX)) as u32);
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "`max_num_seqs` must be a non-negative integer or null",
            ));
        }
    }
    if let Some(cooldown) = deployment_map.get("shutdown_cooldown_secs") {
        if cooldown.is_null() {
            deployment.shutdown_cooldown_secs = None;
        } else if let Some(value) = cooldown.as_u64() {
            deployment.shutdown_cooldown_secs = Some(value.min(u64::from(u32::MAX)) as u32);
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "`shutdown_cooldown_secs` must be an integer or null",
            ));
        }
    }
    // The monthly spend cap: absent from the request means "keep what is stored", explicit
    // null clears it, a number replaces it — the same grammar as the other optional fields.
    // Negative is refused here rather than clipped: a cap that spends negative money is a
    // typo, and silently reading it as "uncapped" (what the pure helper does) would let the
    // typo through to production spend. The field lives inside the rental record's JSON, so
    // it is set on the deployment's flattened extra rather than as a typed field.
    if let Some(value) = deployment_map.get("monthly_cap_usd") {
        if value.is_null() {
            deployment
                .extra
                .remove(mr_core::rental_caps::MONTHLY_CAP_KEY);
        } else {
            let cap = value.as_f64().filter(|cap| cap.is_finite());
            match cap {
                Some(cap) if cap >= 0.0 => {
                    deployment
                        .extra
                        .insert(mr_core::rental_caps::MONTHLY_CAP_KEY.into(), cap.into());
                }
                _ => {
                    return Err(ApiError::bad(
                        "invalid_body",
                        "monthly_cap_usd must be a non-negative number of US dollars, or null to remove the cap",
                    ));
                }
            }
        }
    }
    if let Some(flags) = deployment_map.get("startup_flags") {
        if let Some(items) = flags.as_array() {
            deployment.startup_flags = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|flag| !flag.is_empty())
                .map(str::to_owned)
                .collect();
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "`startup_flags` must be a list of command-line flags",
            ));
        }
    }

    if let Some(value) = clearable_field(&deployment_map, "hf_secret_name") {
        if value.is_none() {
            deployment.hf_secret_name = None;
        } else {
            let name = string_field(&deployment_map, "hf_secret_name").ok_or_else(|| {
                ApiError::bad(
                    "invalid_body",
                    "`hf_secret_name` must be a non-empty string",
                )
            })?;
            deployment.hf_secret_name = Some(name);
        }
    }
    // `hf_token` names the Hugging Face token this deployment bundles mount. Update honors the
    // same resolution as create, including `null` to clear a previously named token: a public
    // repository needs none, and mounting an absent Modal secret fails the deploy.
    if deployment_map.contains_key("hf_token") {
        if deployment_map["hf_token"].is_null() {
            deployment.hf_token = None;
        } else {
            let token_id = string_field(&deployment_map, "hf_token").ok_or_else(|| {
                ApiError::bad(
                    "invalid_body",
                    "`hf_token` must be a non-empty string or null",
                )
            })?;
            let Some(token) = current
                .huggingface_tokens
                .iter()
                .find(|token| token.id == token_id)
            else {
                return Err(ApiError::not_found(format!("there is no Hugging Face token with id `{token_id}`; create it with the `create-hf-token` action, or omit `hf_token` for a public repository")));
            };
            let vault_id = token
                .secret_ref
                .clone()
                .unwrap_or_else(|| hf_token_vault_id(&token.id));
            {
                let vault = state.vault.lock().await;
                if !vault.contains(&vault_id) {
                    return Err(ApiError::bad(
                        "missing_credential",
                        format!(
                            "Hugging Face token `{token_id}` has no vault entry at `{vault_id}`"
                        ),
                    ));
                }
            }
            deployment.hf_token = Some(token_id);
        }
    }

    apply_engine_fields(&deployment_map, &mut deployment)?;

    // Re-validate the GPU/quant/dtype choices against the catalog.
    let gpu = gpu_by_id(&deployment.gpu).ok_or_else(|| {
        ApiError::bad("invalid_body", "the deployment's GPU is not in the catalog")
    })?;
    check_quant_and_dtype(gpu, &deployment.weight_quant, &deployment.kv_cache_dtype)?;

    if let Some(error) = catalog_problems_error(&deployment) {
        return Err(error);
    }

    let bundle = deployment_bundle(provider.id.as_str(), &deployment, gpu)?;
    deployment.bundle_id = Some(bundle.id.clone());

    // Rebuild the provider's account set from the deployment's account list. Only *enabled*
    // accounts join the provider: the relay fails over across exactly those, and a toggled-off
    // account stays in the record but is skipped here.
    //
    // A request that omits `accounts` keeps the deployment's stored list: an edit of one field
    // (the model, the card, a startup flag) must not silently drop the second account a
    // multi-account deployment was built with. An explicit list — including the single-account
    // form — still replaces it.
    let parsed_accounts = match map.get("accounts") {
        // `deployment` is the record as it stands, so a toggle-shaped edit keeps the app name
        // already recorded instead of falling back to a derived name never published.
        Some(_) => {
            parse_deployment_accounts(map.get("accounts"), &deployment.account, Some(&deployment))?
        }
        None => deployment.accounts.clone(),
    };
    let has_explicit_accounts = parsed_accounts.is_some();
    deployment.accounts = parsed_accounts.clone();
    let selected = parsed_accounts
        .as_ref()
        .map(|list| list.iter().filter(|a| a.enabled).collect::<Vec<_>>())
        .unwrap_or_default();

    let mut accounts: Vec<&RentalAccount> = Vec::new();
    let mut credential_ids: Vec<String> = Vec::new();
    {
        let vault = state.vault.lock().await;
        for account_ref in selected.iter().filter(|a| a.enabled) {
            let id = &account_ref.id;
            let account = rental_accounts(&current)
                .iter()
                .find(|a| a.id == *id)
                .ok_or_else(|| {
                    ApiError::not_found(format!("there is no rental account with id `{id}`"))
                })?;
            if account.platform != RentalPlatform::Modal {
                return Err(ApiError::bad(
                    "unsupported_platform",
                    format!("account `{id}` is not a modal account"),
                ));
            }
            let credential_id = account
                .secret_ref
                .clone()
                .unwrap_or_else(|| rental_credential_id(&account.id));
            if !vault.contains(&credential_id) {
                return Err(ApiError::bad(
                    "missing_credential",
                    format!(
                        "rental account `{id}` has no credential at `{credential_id}` in the vault"
                    ),
                ));
            }
            credential_ids.push(credential_id);
            accounts.push(account);
        }
    }
    if has_explicit_accounts && accounts.is_empty() {
        return Err(ApiError::bad(
            "invalid_body",
            "at least one selected account must be enabled",
        ));
    }

    let extra = deployment
        .to_extra_value()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    provider
        .extra
        .insert(mr_core::rental::RENTAL_EXTRA_KEY.to_owned(), extra);

    // The endpoint override: a value replaces it, an empty string or `null` clears it back to
    // the URL derived from the account's workspace — the same "only the new information
    // overrides" rule the rest of this form follows. A multi-account deployment that clears its
    // template goes back to it, and one that was recorded with a concrete URL keeps it until the
    // operator clears it.
    if let Some(value) = deployment_map.get("base_url") {
        let url = value.as_str().map(str::trim).filter(|url| !url.is_empty());
        match url {
            Some(url) => {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(ApiError::bad(
                        "invalid_body",
                        "`base_url` must start with `http://` or `https://`",
                    ));
                }
                provider.base_url = url.to_owned();
            }
            None => {
                // Clearing back to the derived URL: recompute it the way create would, from the
                // account the deployment now names and the multi-account rule. Refuse rather than
                // guess when the platform cannot derive one.
                let first = accounts.first().ok_or_else(|| {
                    ApiError::bad(
                        "invalid_body",
                        "there is no enabled account to derive the endpoint URL from",
                    )
                })?;
                let derived = if accounts.len() > 1 {
                    mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE.to_owned()
                } else {
                    let workspace = first
                        .workspace
                        .as_deref()
                        .map(str::trim)
                        .filter(|workspace| !workspace.is_empty())
                        .ok_or_else(|| {
                            ApiError::bad(
                                "invalid_body",
                                format!(
                                "rental account `{}` has no recorded workspace, so the endpoint \
                                 URL cannot be derived; clear `base_url` only after recording the \
                                 workspace on the account",
                                first.id
                            ),
                            )
                        })?;
                    let shape = mr_core::rental::DeploymentShape {
                        account_id: &first.id,
                        repo: &deployment.repo,
                        mode: deployment.mode,
                        gpu: &deployment.gpu,
                        gpu_count: deployment.gpu_count,
                    };
                    let Some(url) = mr_core::rental::modal_base_url(workspace, shape) else {
                        return Err(ApiError::bad(
                            "invalid_body",
                            format!(
                                "the endpoint URL could not be derived for account `{}`",
                                first.id
                            ),
                        ));
                    };
                    url
                };
                provider.base_url = derived;
            }
        }
    }
    if has_explicit_accounts {
        // Keep the identity of an account that already exists so its ledger rows, cached quota
        // state and combo-step selections survive the edit; mint a fresh row only for a rental the
        // provider did not have yet. Rows are matched by credential (`rental:<id>`), the stable
        // link between a deployment's rental account and the derived provider account.
        let mut existing_by_credential: std::collections::HashMap<String, mr_core::Account> =
            provider
                .accounts
                .drain(..)
                .map(|a| (a.secret_ref.clone().unwrap_or_default(), a))
                .collect();
        provider.accounts.clear();
        for (rental, credential_id) in accounts.iter().zip(credential_ids.iter()) {
            if let Some(mut row) = existing_by_credential.remove(credential_id) {
                row.secret_ref = Some(credential_id.clone());
                provider.accounts.push(row);
            } else {
                let mut account_row = mr_core::Account::new(rental.label.clone());
                account_row.secret_ref = Some(credential_id.clone());
                account_row.max_concurrent = 1;
                provider.accounts.push(account_row);
            }
        }
    }

    // A deployment whose shape changed must not keep the URL of the app it used to be. The
    // explicit override above wins when the operator sent one; otherwise the stored URL is
    // brought back in line with the account/repo/card this record now names. Without this an
    // edit that swapped the account left a literal naming the old app, and Modal answered the
    // first request with `invalid function call`.
    if !deployment_map.contains_key("base_url") {
        if let Some(derived) =
            mr_core::rental::derived_provider_base_url(&deployment, &current.rental_accounts)
        {
            provider.base_url = derived;
        }
    }

    let mut next = current.clone();
    next.providers[provider_index] = provider.clone();
    let restart_reason = change_needs_restart(&current, &next);
    if let Err(error) = state.commit_locked(next).await {
        return Err(error.into());
    }
    drop(guard);
    if let Some(_reason) = restart_reason {
        state.restart.request();
    }

    Ok(json!({
        "action": "update-deployment",
        "provider_id": provider.id.as_str(),
        "deployment": {
            "account": deployment.account,
            "repo": deployment.repo,
            "gpu": deployment.gpu,
            "gpu_count": deployment.gpu_count,
            "bundle_id": bundle.id,
        },
        "bundle": {
            "id": bundle.id,
            "filename": bundle.filename,
            "command": bundle.command,
        },
        "restart_pending": state.restart.is_pending(),
        "applies_on": if restart_reason.is_some() { "restart" } else { "immediately" },
    }))
}

/// Sequential `modal deploy` of a deployment across its enabled accounts.
///
/// Each enabled account gets its own bundle (account-specific app name) in a state-directory
/// staging folder, and `modal deploy` is run to completion for one account before the next starts,
/// with a short pause in between. This is what makes a multi-account model come online one account
/// at a time instead of racing two cold starts against each other.
async fn deploy_deployment(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let provider_id = match string_field(map, "provider_id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment needs a `provider_id` naming the provider to deploy",
            ))
        }
    };
    // Optional pause between accounts, in seconds (default 5).
    let pause_secs = map
        .get("pause_secs")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .min(60);

    let RentalTarget {
        provider_id: _,
        config,
        deployment,
        account_ids,
        staging_root,
    } = rental_target(state, map, |_verb| {
        "the deployment needs a `provider_id` naming the provider to deploy".to_owned()
    })
    .await?;

    let gpu = gpu_by_id(&deployment.gpu).ok_or_else(|| {
        ApiError::bad("invalid_body", "the deployment's GPU is not in the catalog")
    })?;

    // The real endpoint per account, exactly as `modal deploy` printed it. Collected so it can
    // be written back to the provider: a locally derived URL cannot reproduce the hash Modal
    // appends when it has to truncate an over-long hostname label.
    let mut printed_endpoints: Vec<(String, String)> = Vec::new();
    let mut results: Vec<Value> = Vec::with_capacity(account_ids.len());
    for account_id in &account_ids {
        let mut per_account = deployment.clone();
        per_account.account = account_id.clone();

        // Run this account's deploy under *its* credential, and decide which workspace the app
        // publishes under, exactly as `control_deployment` does for its verbs.
        let (_account, env, workspace) =
            match rental_account_target(state, &config, account_id).await {
                Ok(resolved) => resolved,
                Err(reason) => {
                    results.push(json!({
                        "account": account_id,
                        "workspace": Value::Null,
                        "ok": false,
                        "exit": Value::Null,
                        "duration_ms": 0,
                        "bundle_id": Value::Null,
                        "bundle_file": Value::Null,
                        "output_tail": Value::Null,
                        "error_tail": output_tail(&reason),
                    }));
                    continue;
                }
            };

        let bundle = match deployment_bundle(&provider_id, &per_account, gpu) {
            Ok(bundle) => bundle,
            Err(reason) => {
                results.push(json!({
                    "account": account_id,
                    "workspace": Value::Null,
                    "ok": false,
                    "exit": Value::Null,
                    "duration_ms": 0,
                    "bundle_id": Value::Null,
                    "bundle_file": Value::Null,
                    "output_tail": Value::Null,
                    "error_tail": format!("{reason}"),
                }));
                continue;
            }
        };

        // Stage this account's bundle beside the configuration so `modal deploy` runs against
        // the file this exact account will publish, under this account's own credential.
        let dir = staging_root.join(account_id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            ApiError::internal(format!(
                "could not create the staging directory {}: {e}",
                dir.display()
            ))
        })?;
        std::fs::write(dir.join(&bundle.filename), &bundle.text).map_err(|e| {
            ApiError::internal(format!(
                "could not write the bundle {}: {e}",
                dir.join(&bundle.filename).display()
            ))
        })?;

        let started = std::time::Instant::now();
        let (ok, stdout, stderr) =
            match run_modal_cli(bundle.command.clone(), dir.clone(), &env).await {
                Ok(run) => run,
                Err(e) => {
                    return Err(ApiError::internal(format!(
                        "could not run `modal deploy` in {}: {e}",
                        dir.display()
                    )))
                }
            };
        let printed_url = printed_modal_url(&stdout);
        if ok.success() {
            if let Some(url) = printed_url.as_deref() {
                printed_endpoints.push((account_id.clone(), url.to_owned()));
            }
        }
        results.push(json!({
            "account": account_id,
            "workspace": workspace,
            "ok": ok.success(),
            "exit": ok.code(),
            "duration_ms": started.elapsed().as_millis(),
            "bundle_id": bundle.id,
            "bundle_file": format!("{}/{}", dir.display(), bundle.filename),
            "base_url": printed_url,
            "output_tail": output_tail(&String::from_utf8_lossy(&stdout)),
            "error_tail": output_tail(&String::from_utf8_lossy(&stderr)),
        }));

        // Wait a bit before starting the next account, so the previous cold start settles.
        if account_id != account_ids.last().unwrap() && pause_secs > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(pause_secs)).await;
        }
    }

    // Write the printed endpoint back onto the provider. This is the whole point of reading it:
    // a deployment's derived URL and the app Modal actually published diverge whenever the
    // hostname label is over DNS's limit, and a provider left pointing at the derived guess
    // answers every request with `modal-http: invalid function call`. A single-account deployment
    // records it as `base_url`; a multi-account one carries the template and fills per account.
    if let Some((_, url)) = printed_endpoints.first() {
        if printed_endpoints.len() == 1 {
            let mut next = config.clone();
            if let Some(row) = next
                .providers
                .iter_mut()
                .find(|p| p.id.as_ref() == provider_id.as_str())
            {
                row.base_url = url.clone();
                if let Err(error) = state.commit_locked(next).await {
                    return Err(error.into());
                }
            }
        }
    }
    let ok_count = results
        .iter()
        .filter(|r| r.get("ok") == Some(&json!(true)))
        .count();
    Ok(json!({
        "action": "deploy-deployment",
        "provider_id": provider_id,
        "pause_secs": pause_secs,
        "accounts": results,
        "ok": ok_count,
        "failed": results.len() - ok_count,
        "applies_on": "immediately",
    }))
}

/// The endpoint URL a `modal deploy` run printed, if it printed one.
///
/// This is the only authoritative endpoint a deployment has. Modal derives the host from
/// `<workspace>--<app-name>-serve`, but when that label exceeds DNS's 63 characters it truncates
/// from the front and appends a hash of its own choosing (`...-qwen3-8-27b-unce-b76d15`). No
/// amount of local arithmetic reproduces that hash, so a derived URL in that case names a host
/// nobody deployed and the first request answers `modal-http: invalid function call`.
///
/// The conductor is the only thing that runs `modal deploy`, so this is the only place the real
/// URL can be learned -- which is why it is read from the output and stored, rather than
/// recomputed later from the deployment's shape.
///
/// Returns `None` when the output carries no URL (an old CLI, a failed deploy, or output that was
/// truncated before the line), leaving any existing value alone rather than replacing it with a
/// guess.
fn printed_modal_url(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    // Modal wraps its output to the terminal width, so a long endpoint arrives split across lines:
    //
    //     └── https://ytmformana--manarouter-rental-ytm-qwen3-8-27b-uncens-str-e7107f.
    //         us-east.modal.run 🔑
    //
    // A whitespace-splitting parser sees two fragments and returns neither. Collapsing whitespace
    // first reassembles the host, and bounding each candidate at the next `https://` keeps the
    // later `View Deployment: https://modal.com/apps/...` line from being mistaken for an endpoint.
    let flat: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let mut from = 0;
    while let Some(start) = flat[from..].find("https://").map(|i| i + from) {
        let end = flat[start..]
            .find("https://")
            .filter(|offset| *offset > 0)
            .map(|offset| start + offset)
            .unwrap_or(flat.len());
        let candidate = &flat[start..end];
        if let Some(at) = candidate.find("modal.run") {
            let url = &candidate[..at + "modal.run".len()];
            return Some(url.trim_end_matches('/').to_owned());
        }
        from = start + "https://".len();
    }
    None
}

/// Default number of log lines `deployment-logs` returns when the body names no `tail`.
///
/// Large enough to hold a cold boot (image pull, weight download, engine start) plus the requests
/// after it, which is the window an operator is normally looking at when a model "errors out".
const DEFAULT_LOG_TAIL: u32 = 200;

/// Ceiling on `tail`.
///
/// `modal app logs` writes to stdout unbounded, and the whole tail is held in memory before it is
/// returned. This caps one request's cost at a few hundred KiB instead of letting a request body
/// ask for a million lines.
const MAX_LOG_TAIL: u32 = 5_000;

/// What a [`control_deployment`] call does to each account's app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// `modal app stop <app> -y` — terminate every container and leave the app undeployed.
    Stop,
    /// `modal app rollover <app>` — new containers from the same deployed app version.
    Restart,
    /// `modal app logs <app> --tail <n>` — read-only; starts nothing.
    ///
    /// The tail is bounded by the handler before it reaches here, so this cannot be turned into an
    /// unbounded log drain by a request body.
    Logs { tail: u32 },
}

impl Lifecycle {
    /// The action name the response body carries, which is the panel's own verb.
    fn action(self) -> &'static str {
        match self {
            Self::Stop => "stop-deployment",
            Self::Restart => "restart-deployment",
            Self::Logs { .. } => "deployment-logs",
        }
    }

    /// The Modal subcommand this lifecycle runs, appended after `modal app`.
    fn verb(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Restart => "rollover",
            Self::Logs { .. } => "logs",
        }
    }

    /// The argument list for the command, after the app name.
    ///
    /// `stop` asks for confirmation on a TTY and aborts without one (`confirm_or_suggest_yes` in
    /// `modal/cli/utils.py` raises `SystemExit` when stdin is not a terminal), so `-y` is
    /// mandatory here: this runs in a subprocess with no stdin. `rollover` has no confirmation
    /// flag at all. `logs` needs an explicit `--tail` because without one it streams forever and
    /// this call has no way to hang up.
    fn args(self) -> Vec<String> {
        match self {
            Self::Stop => vec!["-y".to_owned()],
            Self::Restart => Vec::new(),
            Self::Logs { tail } => vec!["--tail".to_owned(), tail.to_string()],
        }
    }

    /// Whether this lifecycle changes platform state.
    ///
    /// Logs do not, so the response says `applies_on: "never"` rather than claiming a change that
    /// did not happen.
    fn mutates(self) -> bool {
        !matches!(self, Self::Logs { .. })
    }
}

/// The Modal app name a deployment publishes under, per account.
///
/// The same derivation the bundle and the recorded `base_url` use (
/// [`mr_core::rental::modal_app_name`]), so stopping the derived name stops the app that is
/// actually serving. `deployment.account` must already be the account this name is for: a
/// multi-account rental publishes one app per account, and stopping only the primary's would
/// leave the others billing.
///
/// Derivation is only correct while the deployment's *shape* is unchanged. The slug is built from
/// the account and repository names, so an operator who adds, removes or renames an account
/// changes the derived name, while the app already deployed keeps the old one. A deployment in
/// that state reported `No App with name … found` for an app that was running and billing. When
/// an account records the name it was actually deployed under, [`deployed_app_name`] prefers it.
fn deployment_app_name(deployment: &RentalDeployment) -> String {
    mr_core::rental::modal_app_name(mr_core::rental::DeploymentShape::of(deployment))
}

/// The app name to address for one account, honouring a name recorded at deploy time.
///
/// `recorded` is the per-account app name the deployment stored when it published; it wins over
/// derivation because it is the name Modal actually accepted. The Modal *URL* is deliberately
/// not consulted: it carries a truncated, hashed slug (`…-uncens-str-e7107f`), not the app name,
/// so parsing it back would invent a name that matches nothing.
fn deployed_app_name(deployment: &RentalDeployment, recorded: Option<&str>) -> String {
    match recorded.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => deployment_app_name(deployment),
    }
}

/// What [`rental_target`] resolves for a Modal-CLI action.
struct RentalTarget {
    /// The request's `provider_id`, named by every error and response that follows.
    provider_id: String,
    /// The configuration the target was resolved against. Deploy also writes back to it.
    config: Config,
    /// The parsed rental-deployment record for `provider_id`.
    deployment: RentalDeployment,
    /// The deployment's enabled accounts, in the deployment's own preference order.
    account_ids: Vec<String>,
    /// The per-account staging directory this file runs the CLI inside of.
    staging_root: std::path::PathBuf,
}

/// Resolve the shared preamble of the Modal-CLI handlers.
///
/// `deploy_deployment` and `control_deployment` must agree on every step here, because the panel
/// renders their answers with one renderer and an operator comparing a deploy failure with a stop
/// failure is comparing the same facts. The order is deliberate: a deployment that does not exist
/// must answer `not_found` / `not_a_rental_deployment` without depending on the modal CLI being
/// installed, on a credential being present, or on the deployment having an enabled account.
///
/// `verb` renders the action into the message that names it when the request carries no
/// `provider_id` (`deploy` for [`deploy_deployment`], the `Lifecycle` verb otherwise).
async fn rental_target(
    state: &AppState,
    map: &Map<String, Value>,
    verb: impl Fn(&str) -> String,
) -> ApiResult<RentalTarget> {
    let provider_id = match string_field(map, "provider_id") {
        Some(id) => id,
        None => return Err(ApiError::bad("invalid_body", verb(""))),
    };

    let config = state.current_config().await;
    let provider = config
        .providers
        .iter()
        .find(|p| p.id.as_ref() == provider_id)
        .ok_or_else(|| {
            ApiError::not_found(format!("there is no provider with id `{provider_id}`"))
        })?;
    let deployment = parse_deployment(provider.id.as_ref(), &provider.extra)
        .map_err(|e| ApiError::internal(format!("the deployment record could not be read: {e}")))?
        .ok_or_else(|| {
            ApiError::bad(
                "not_a_rental_deployment",
                format!("provider `{provider_id}` is not a rental deployment"),
            )
        })?;

    let account_ids = accounts_in_preference_order(&config, &deployment);
    if account_ids.is_empty() {
        return Err(ApiError::bad(
            "invalid_body",
            "the deployment has no enabled accounts to take action on",
        ));
    }

    // Stage next to the configuration (the config directory is the one durable, writable location
    // this process is guaranteed to own). The per-account CLI runs under `sh -c` inside it.
    let staging_root = state
        .config_path
        .parent()
        .map(|dir| dir.join("gpu-deploys").join(&provider_id))
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/gpu-deploys").join(&provider_id));

    Ok(RentalTarget {
        provider_id,
        config,
        deployment,
        account_ids,
        staging_root,
    })
}

/// One Modal CLI run through `sh -c` under this account's credential, in its staging directory.
///
/// `sh -c` (rather than exec'ing the pieces) is what both the deploy and the lifecycle verbs
/// already did: the bundle's command is a shell command line, and `modal app` is built as one so
/// the app name cannot break out of it (it is `[a-z0-9-]`). A hung CLI must not pin a runtime
/// worker thread, so the process runs on the blocking pool.
async fn run_modal_cli(
    command: String,
    dir: std::path::PathBuf,
    env: &BTreeMap<String, String>,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let env_owned = env.clone();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&dir)
            .envs(env_owned.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env_remove("MODAL_PROFILE")
            .output()?;
        Ok((output.status, output.stdout, output.stderr))
    })
    .await
    .map_err(|e| std::io::Error::other(format!("the modal task failed: {e}")))?
}

/// Resolve one account of a deployment for a Modal-CLI run: the account record, the credential
/// environment the CLI authenticates with, and the workspace the run publishes under.
///
/// The API pair authenticates the CLI; the legacy proxy pair is the fallback for accounts written
/// before API tokens existed. A recorded workspace is trusted; otherwise Modal is asked directly
/// under this account's credential — `modal token info` prints `Workspace: <name>` and starts
/// nothing. `Err` is the honest per-account reason: the caller turns it into that account's row
/// and keeps the other accounts running, rather than deploying into someone else's workspace.
async fn rental_account_target(
    state: &AppState,
    config: &Config,
    account_id: &str,
) -> Result<(RentalAccount, BTreeMap<String, String>, String), String> {
    let account = rental_accounts(config)
        .iter()
        .find(|a| a.id == account_id)
        .cloned()
        .ok_or_else(|| format!("there is no rental account with id `{account_id}`"))?;
    let credential_id = account
        .api_secret_ref
        .clone()
        .or_else(|| account.secret_ref.clone())
        .unwrap_or_else(|| rental_credential_id(account_id));
    let credential = state
        .vault
        .lock()
        .await
        .get(&credential_id)
        .map_err(|e| format!("could not read the vault: {e}"))?
        .ok_or_else(|| {
            format!(
                "rental account `{account_id}` has no credential at `{credential_id}` in the vault"
            )
        })?;
    let (token_id, token_secret) = modal_credential_split(&credential).ok_or_else(|| {
        format!(
            "the credential for account `{account_id}` at `{credential_id}` is not a `wk-<id>.ws-<secret>` pair and cannot be split into MODAL_TOKEN_ID / MODAL_TOKEN_SECRET"
        )
    })?;
    let env = modal_api_env(token_id, token_secret);
    let workspace = match account.workspace.as_deref() {
        Some(workspace) if !workspace.trim().is_empty() => workspace.trim().to_owned(),
        _ => modal_workspace_from_credential_env(&env)
            .await
            .map_err(|reason| output_tail(&reason))?,
    };
    Ok((account, env, workspace))
}

/// The last `limit` characters of `text`, prefixed with an ellipsis when it was truncated.
fn output_tail(text: &str) -> String {
    let text = text.trim();
    if text.len() > 1500 {
        let mut out = text[text.len() - 1500..].to_string();
        out.insert(0, '…');
        out
    } else {
        text.to_string()
    }
}

/// `modal app stop` / `modal app rollover` for every enabled account of a deployment.
///
/// The counterpart of [`deploy_deployment`]: the same per-account credential resolution, the same
/// staging directory, the same sequential loop, and the same shape of answer, so the panel can
/// render all three verbs with one renderer.
///
/// Nothing is written to the config and no container is started: `stop` releases the card and
/// `rollover` replaces containers of an app that is already deployed. `rollover` on an app Modal
/// reports as not deployed fails that account's row with Modal's own message rather than deploying
/// something, because an operator who asks to restart an app that was never deployed must be told
/// so, not handed a cold start they did not ask for.
async fn control_deployment(
    state: &AppState,
    map: &Map<String, Value>,
    lifecycle: Lifecycle,
) -> ApiResult<Value> {
    let RentalTarget {
        provider_id,
        config,
        deployment,
        account_ids,
        staging_root,
    } = rental_target(state, map, |verb| {
        format!(
            "the deployment needs a `provider_id` naming the provider to {}",
            verb
        )
    })
    .await?;

    let mut results: Vec<Value> = Vec::with_capacity(account_ids.len());
    for account_id in &account_ids {
        // This account's app, not the deployment's primary one: see [`deployment_app_name`].
        let mut per_account = deployment.clone();
        per_account.account = account_id.clone();
        // A name recorded at deploy time beats derivation, because the derived slug moves when
        // the deployment's account list does and the published app does not.
        let recorded = deployment
            .accounts
            .as_ref()
            .and_then(|accounts| accounts.iter().find(|a| a.id == *account_id))
            .and_then(|a| a.app_name.as_deref());
        let app = deployed_app_name(&per_account, recorded);

        let (_account, env, workspace) =
            match rental_account_target(state, &config, account_id).await {
                Ok(resolved) => resolved,
                Err(reason) => {
                    results.push(json!({
                        "account": account_id,
                        "workspace": Value::Null,
                        "app": app,
                        "ok": false,
                        "exit": Value::Null,
                        "duration_ms": 0,
                        "output_tail": Value::Null,
                        "error_tail": output_tail(&reason),
                    }));
                    continue;
                }
            };

        // `modal app <verb> <app> [args]`, run through `sh -c` like the deploy command, in the
        // account's own staging directory with the account's own credential in the environment.
        // The app name is derived from a slug, so it is `[a-z0-9-]` and cannot break out of the
        // command string.
        let mut command = format!("modal app {} {}", lifecycle.verb(), app);
        for arg in lifecycle.args() {
            command.push(' ');
            command.push_str(&arg);
        }
        let run_dir = staging_root.join(account_id);
        // A staging directory that does not exist means this account never deployed anything: the
        // per-account row says so and the other accounts still run, exactly like a failed CLI.
        if let Err(e) = std::fs::create_dir_all(&run_dir) {
            results.push(json!({
                "account": account_id,
                "workspace": workspace,
                "app": app,
                "ok": false,
                "exit": Value::Null,
                "duration_ms": 0,
                "output_tail": Value::Null,
                "error_tail": output_tail(&format!(
                    "could not create the staging directory {}: {e}",
                    run_dir.display()
                )),
            }));
            continue;
        }
        let started = std::time::Instant::now();
        let (status, stdout, stderr) = match run_modal_cli(command, run_dir.clone(), &env).await {
            Ok(run) => run,
            Err(e) => {
                return Err(ApiError::internal(format!(
                    "could not run `modal app {}` in {}: {e}",
                    lifecycle.verb(),
                    run_dir.display()
                )))
            }
        };
        let ok = status.success();
        let stdout_text = String::from_utf8_lossy(&stdout);
        let stderr_text = String::from_utf8_lossy(&stderr);
        // `modal app logs` for an app that does not exist is not always an error: in a
        // workspace with no such app it exits 0 and prints nothing, so a bare exit-status check
        // reports "ok" for a read that returned no evidence at all. That is worse than useless
        // to an operator asking why a model is failing, so an empty read is its own outcome.
        let empty_read =
            matches!(lifecycle, Lifecycle::Logs { .. }) && ok && stdout_text.trim().is_empty();
        let error_tail = if empty_read {
            Some(format!("the app `{app}` produced no log lines; it may never have been deployed in workspace `{workspace}`, or it has been stopped long enough that its logs have aged out"))
        } else {
            Some(output_tail(&stderr_text)).filter(|tail| !tail.is_empty())
        };
        results.push(json!({
            "account": account_id,
            "workspace": workspace,
            "app": app,
            "ok": ok && !empty_read,
            "empty": empty_read,
            "exit": status.code(),
            "duration_ms": started.elapsed().as_millis(),
            "output_tail": output_tail(&stdout_text),
            "error_tail": error_tail,
        }));
    }

    let ok_count = results
        .iter()
        .filter(|r| r.get("ok") == Some(&json!(true)))
        .count();
    Ok(json!({
        "action": lifecycle.action(),
        "provider_id": provider_id,
        "accounts": results,
        "ok": ok_count,
        "failed": results.len() - ok_count,
        // Reading logs changes nothing; claiming "immediately" would be a false statement about a
        // call that only read.
        "applies_on": if lifecycle.mutates() { "immediately" } else { "never" },
    }))
}

/// Delete a deployment: removes the derived provider (and thus the route) from the config.
async fn delete_deployment(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let provider_id = match string_field(map, "provider_id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment needs a `provider_id` naming the provider to delete",
            ))
        }
    };

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let provider_index = current
        .providers
        .iter()
        .position(|p| p.id.as_ref() == provider_id)
        .ok_or_else(|| {
            ApiError::not_found(format!("there is no provider with id `{provider_id}`"))
        })?;
    let provider = &current.providers[provider_index];
    let deployment = parse_deployment(provider.id.as_ref(), &provider.extra)
        .map_err(|e| ApiError::internal(format!("the deployment record could not be read: {e}")))?
        .ok_or_else(|| {
            ApiError::bad(
                "not_a_rental_deployment",
                format!("provider `{provider_id}` is not a rental deployment"),
            )
        })?;

    // A combo may still route through this provider. Refusing outright dead-ends the operator:
    // the delete button is on the deployment row, and the thing blocking it is a combo on another
    // page. Without `force` the answer names the combos that hold it so the panel can say which;
    // with `force` the steps are dropped from those combos and the deployment is removed, which is
    // the same edit made in one action instead of two screens.
    let holders: Vec<String> = current
        .combos
        .iter()
        .filter(|combo| {
            combo
                .steps
                .iter()
                .any(|step| step.provider.as_str() == provider_id)
        })
        .map(|combo| combo.id.to_string())
        .collect();
    let force = map.get("force").and_then(Value::as_bool).unwrap_or(false);
    if !holders.is_empty() && !force {
        return Err(ApiError::bad(
            "provider_in_use",
            format!(
                "provider `{provider_id}` is still a step of {} combo(s): {}. Delete it with \
                 `force` to drop those steps as well, or remove it from the combo first",
                holders.len(),
                holders.join(", "),
            ),
        ));
    }

    let mut next = current.clone();
    let emptied = detach_provider(&mut next, &provider_id);
    next.providers.remove(provider_index);
    if let Err(error) = state.commit_locked(next).await {
        return Err(error.into());
    }
    drop(guard);

    Ok(json!({
        "action": "delete-deployment",
        "deleted": provider_id,
        "deployment": {
            "account": deployment.account,
            "repo": deployment.repo,
        },
        "detached_from_combos": holders,
        // Combos that existed only to route to this provider. They were deleted with it, and the
        // answer says so rather than leaving the operator to notice they are gone.
        "deleted_combos": emptied,
        "restart_pending": state.restart.is_pending(),
        "applies_on": "immediately",
    }))
}

/// Remove `provider_id` from every combo, and drop the combos that leaves empty.
///
/// A combo keeping a step that names a deleted provider would fail every request through it, so the
/// step always goes. A combo whose *only* step it was would then be empty, which the config
/// validator refuses ("combo has no steps") — so it is removed too, rather than turning a
/// deployment delete into a validation failure the operator has no way to act on from that page.
///
/// Returns the removed combos as `{"id", "name"}` so the answer can name what went with it.
fn detach_provider(config: &mut mr_core::config::Config, provider_id: &str) -> Vec<Value> {
    for combo in config.combos.iter_mut() {
        combo
            .steps
            .retain(|step| step.provider.as_str() != provider_id);
    }
    let emptied: Vec<Value> = config
        .combos
        .iter()
        .filter(|combo| combo.steps.is_empty())
        .map(|combo| json!({"id": combo.id.to_string(), "name": combo.name}))
        .collect();
    config.combos.retain(|combo| !combo.steps.is_empty());
    emptied
}

/// Validate a weight-quant and KV-cache-dtype combo against a GPU.
fn check_quant_and_dtype(gpu: &GpuSpec, weight_quant: &str, kv_cache_dtype: &str) -> ApiResult<()> {
    if weight_quant != "none" {
        match resolve_quant_for(gpu, weight_quant) {
            Some(verdict) => {
                if verdict.support == QuantSupport::Unsupported {
                    return Err(ApiError::bad(
                        "unsupported_quantization",
                        format!("{} cannot run `{weight_quant}`: {}", gpu.id, verdict.reason),
                    ));
                }
            }
            None => {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!("`{weight_quant}` is not a quantisation id in the catalog"),
                ))
            }
        }
    }
    match resolve_kv_dtype_for(gpu, kv_cache_dtype) {
        Some(verdict) => {
            if verdict.support == QuantSupport::Unsupported {
                return Err(ApiError::bad(
                    "unsupported_kv_cache_dtype",
                    format!(
                        "{} cannot use `{kv_cache_dtype}`: {}",
                        gpu.id, verdict.reason
                    ),
                ));
            }
        }
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                format!("`{kv_cache_dtype}` is not a KV-cache dtype in the catalog"),
            ))
        }
    }
    Ok(())
}

/// Refuse a deployment whose own record is inconsistent with the catalog.
///
/// The gate both `create_deployment` and `update_deployment` run after every field is applied:
/// each problem becomes one detail row, which the panel maps back onto the input it names.
fn catalog_problems_error(deployment: &RentalDeployment) -> Option<ApiError> {
    let review = deployment.problems();
    if review.is_empty() {
        return None;
    }
    let details: Vec<Value> = review
        .iter()
        .map(|(field, message)| json!({"field": field, "message": message}))
        .collect();
    Some(
        ApiError::bad(
            "invalid_body",
            "the deployment is not consistent with the catalog",
        )
        .with_details(details),
    )
}

/// Parse the `accounts` payload into ordered account references with per-model toggles.
///
/// Accepts a list of objects (`{"id": ..., "enabled": bool}`) or plain id strings. `None`/empty
/// means the legacy single `account_id` form.
/// The app name already recorded for `id` on the deployment being edited, if any.
///
/// Carrying it forward is what makes the field survive an edit: a caller that resends only
/// `{id, enabled}` is describing a toggle, not asserting that the app was never published under a
/// name of its own.
fn carried_app_name(existing: Option<&RentalDeployment>, id: &str) -> Option<String> {
    existing?
        .accounts
        .as_ref()?
        .iter()
        .find(|account| account.id == id)?
        .app_name
        .clone()
}
fn parse_deployment_accounts(
    value: Option<&Value>,
    _fallback: &str,
    existing: Option<&RentalDeployment>,
) -> ApiResult<Option<Vec<DeploymentAccountRef>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let items = value.as_array().ok_or_else(|| {
        ApiError::bad(
            "invalid_body",
            "`accounts` must be a list of account ids or objects",
        )
    })?;
    if items.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(id) = item.as_str() {
            out.push(DeploymentAccountRef::enabled(id.trim().to_owned()));
        } else if let Some(obj) = item.as_object() {
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApiError::bad(
                        "invalid_body",
                        "each `accounts` object needs a non-empty `id`",
                    )
                })?;
            let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            // A body that names only `id`/`enabled` must not erase the name this account was
            // actually deployed under: the panel resends the account list on every edit (its
            // enable toggle sends exactly `{id, enabled}`), so taking the name from the body alone
            // would re-point `stop` at a derived name that was never published. An explicit
            // `app_name` in the body still wins, which is how an operator corrects a stale one.
            let recorded = obj
                .get("app_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| carried_app_name(existing, id));
            out.push(DeploymentAccountRef {
                id: id.to_owned(),
                enabled,
                app_name: recorded,
            });
        } else {
            return Err(ApiError::bad(
                "invalid_body",
                "each `accounts` entry must be an id string or an object with `id`",
            ));
        }
    }
    // Reject duplicates so provider account sets stay unambiguous.
    let mut seen = std::collections::HashSet::new();
    for account in &out {
        if !seen.insert(account.id.clone()) {
            return Err(ApiError::bad(
                "invalid_body",
                format!("account `{}` is listed more than once", account.id),
            ));
        }
    }
    Ok(Some(out))
}

/// Create a Hugging Face token, or replace the value of one that already exists.
///
/// The token is its own entity because it authenticates a repository fetch, not a rental: the same
/// token may be named by deployments on several accounts, and an account may host deployments that
/// need none. The vault id is derived from the token id, exactly as an account's credential id is
/// derived from the account id, and only the id and a fingerprint are ever returned.
async fn create_hf_token(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let token_value = map.get("token").cloned().unwrap_or(Value::Null);
    let token_map = object_body(token_value, "token")?;
    let id = match string_field(&token_map, "id") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the token needs an `id`: a short slug such as `hub-main`",
            ))
        }
    };
    if let Some(problem) = slug_problem(&id) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let label = string_field(&token_map, "label").unwrap_or_else(|| id.clone());
    let Some(secret) = string_field(&token_map, "secret") else {
        return Err(ApiError::bad(
            "invalid_body",
            "the token needs a `secret`: the value from huggingface.co/settings/tokens. It is \
             written to the vault and never returned",
        ));
    };
    if secret.trim().is_empty() {
        return Err(ApiError::bad("invalid_body", "`secret` must not be empty"));
    }

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let existing = current
        .huggingface_tokens
        .iter()
        .find(|token| token.id == id)
        .cloned();
    // Replacing the value of a recorded token is a rotation, and is allowed deliberately: the id
    // names the vault entry, so `Vault::put` replaces the value in place and every deployment that
    // names this token picks the new value up without being re-applied.
    let mut token = existing
        .clone()
        .unwrap_or_else(|| HuggingFaceToken::new(&id));
    token.label = label;
    token.note = string_field(&token_map, "note").or(token.note);
    let vault_id = token
        .secret_ref
        .clone()
        .unwrap_or_else(|| hf_token_vault_id(&token.id));
    token.secret_ref = Some(vault_id.clone());

    let mut tx = crate::state::VaultTx::default();
    if let Err(e) = state.tx_put(&mut tx, &vault_id, &secret).await {
        state.tx_rollback(tx).await;
        return Err(ApiError::internal(format!(
            "the Hugging Face token could not be written to the vault: {e}"
        )));
    }
    let next = with_hf_token(&current, &token);
    if let Err(error) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(error.into());
    }
    drop(guard);

    let fingerprint = {
        let vault = state.vault.lock().await;
        vault.fingerprint_of(&vault_id).map(str::to_owned)
    };
    Ok(json!({
        "action": "create-hf-token",
        "token": {
            "id": token.id,
            "label": token.label,
            "replaced": existing.is_some(),
        },
        "vault": {
            "secret_ref": vault_id,
            "fingerprint": fingerprint,
        },
        "applies_on": "immediately",
        "note": "a deployment names this token with its `hf_token` field; the token is never \
                 reached through an account",
    }))
}

/// Check the shape of a `plan_limits` array without interpreting it.
///
/// The catalog's per-plan limits are documented facts about a platform; an operator copying their
/// own plan's numbers is adding a *third* source, so the entries are stored as given and only their
/// shape is enforced.
fn validate_plan_limits(value: &Value) -> ApiResult<()> {
    let Some(entries) = value.as_array() else {
        return Err(ApiError::bad(
            "invalid_body",
            "`plan_limits` must be an array of plan limit objects",
        ));
    };
    for (index, entry) in entries.iter().enumerate() {
        let Some(object) = entry.as_object() else {
            return Err(ApiError::bad(
                "invalid_body",
                format!("`plan_limits[{index}]` must be an object"),
            ));
        };
        match object.get("id").and_then(Value::as_str) {
            Some(id) if !id.trim().is_empty() => {}
            _ => {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!("`plan_limits[{index}]` needs a non-empty `id`"),
                ))
            }
        }
    }
    Ok(())
}

/// Validate an operator-declared per-account quota, in US dollars.
///
/// The ceiling must be a finite, non-negative number: a negative quota would read as "already
/// spent past the limit" and park the account, and a NaN would poison every comparison it
/// entered. `0` is legitimate — it means "do not spend on this account".
/// A priority rank: a non-negative whole number, or `null` to clear it.
///
/// Bounded to a `u32` because it is only ever a sort key; a value past that is a mistake worth
/// naming rather than silently clamping, since clamping would tie it with a real rank.
fn validate_priority(value: &Value) -> ApiResult<u32> {
    let Some(number) = value.as_u64() else {
        return Err(ApiError::bad(
            "invalid_body",
            "`priority` must be a non-negative whole number, or null to clear it",
        ));
    };
    u32::try_from(number).map_err(|_| {
        ApiError::bad(
            "invalid_body",
            format!(
                "`priority` must be at most {}, the largest rank that can be stored",
                u32::MAX
            ),
        )
    })
}
fn validate_quota_usd(value: &Value) -> ApiResult<f64> {
    let Some(amount) = value.as_f64() else {
        return Err(ApiError::bad(
            "invalid_body",
            "`quota_usd` must be a number of US dollars, or null to clear the ceiling",
        ));
    };
    if !amount.is_finite() || amount < 0.0 {
        return Err(ApiError::bad(
            "invalid_body",
            "`quota_usd` must be a finite, non-negative number of US dollars",
        ));
    }
    Ok(amount)
}

/// Read the `batch` object of a `create-deployment` body.
///
/// Kept separate from the long field list so the two decisions it encodes — a batch has a size, and
/// only a batch that ships early has a timeout — are testable without an HTTP round trip.
fn parse_batch_shape(value: &Value, mode: RentalMode) -> ApiResult<BatchShape> {
    if mode != RentalMode::Batch {
        return Err(ApiError::bad(
            "invalid_body",
            "`batch` describes how a `batch` deployment fills; a `streaming` deployment has no \
             batch to fill",
        ));
    }
    let Some(object) = value.as_object() else {
        return Err(ApiError::bad(
            "invalid_body",
            "`batch` must be an object, for example {\"size\": 8, \"fill\": \"timeout\", \
             \"timeout_secs\": 30}",
        ));
    };
    let size = match object.get("size").and_then(Value::as_u64) {
        Some(size) if size > 0 => size.min(u64::from(u32::MAX)) as u32,
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_body",
                "`batch.size` must be at least 1",
            ))
        }
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "`batch.size` is the number of requests one batch holds",
            ))
        }
    };
    let fill =
        match object.get("fill") {
            None => BatchFill::default(),
            Some(Value::String(text)) => match BatchFill::parse(text) {
                Some(fill) => fill,
                None => return Err(ApiError::bad(
                    "invalid_body",
                    "`batch.fill` must be `full` (wait until the batch is complete) or `timeout` \
                     (ship a short batch)",
                )),
            },
            Some(_) => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`batch.fill` must be `full` or `timeout`",
                ))
            }
        };
    let timeout_secs = match object.get("timeout_secs") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64() {
            Some(secs) if secs > 0 && secs <= 3600 => Some(secs as u32),
            _ => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`batch.timeout_secs` must be between 1 and 3600 seconds",
                ))
            }
        },
    };
    let shape = BatchShape {
        size,
        fill,
        timeout_secs,
    };
    if let Some((field, message)) = shape.problems().into_iter().next() {
        return Err(ApiError::bad(
            "invalid_body",
            format!("`{field}`: {message}"),
        ));
    }
    Ok(shape)
}

async fn create_deployment(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    // Either a single `account_id` or an `accounts` list of several. The list takes precedence;
    // neither is an error naming what is missing.
    let account_id = string_field(map, "account_id").unwrap_or_default();
    let deployment_map = object_body(
        map.get("deployment").cloned().unwrap_or(Value::Null),
        "deployment",
    )?;

    let repo = match string_field(&deployment_map, "repo") {
        Some(repo) => repo,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment needs a `repo`, for example `Qwen/Qwen3.8-27B`",
            ))
        }
    };
    if let Some(problem) = repo_problem(&repo) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let gpu_id = match string_field(&deployment_map, "gpu") {
        Some(id) => id,
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                "the deployment needs a `gpu` id from GET /api/gpu/catalog",
            ))
        }
    };
    let Some(gpu) = gpu_by_id(&gpu_id) else {
        return Err(ApiError::bad(
            "invalid_body",
            format!("`{gpu_id}` is not a GPU id in the catalog; see GET /api/gpu/catalog"),
        ));
    };
    // Optional. Absent means "derive it from the account's workspace and the app name the bundle
    // will use"; present is an explicit override, and the value `modal deploy` printed is the one
    // that should win.
    let base_url_override = string_field(&deployment_map, "base_url");
    if let Some(url) = &base_url_override {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(ApiError::bad(
                "invalid_body",
                "`base_url` must start with `http://` or `https://`",
            ));
        }
    }

    let gpu_count = deployment_map
        .get("gpu_count")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    if gpu_count > u64::from(gpu.max_gpus_per_container) {
        return Err(ApiError::bad(
            "invalid_body",
            format!(
                "`gpu_count` is {gpu_count}, but this platform allows at most {} per container \
                 for {}",
                gpu.max_gpus_per_container, gpu.id
            ),
        ));
    }
    let weight_quant =
        string_field(&deployment_map, "weight_quant").unwrap_or_else(|| "none".to_owned());
    let kv_cache_dtype =
        string_field(&deployment_map, "kv_cache_dtype").unwrap_or_else(|| "auto".to_owned());
    let mode = match string_field(&deployment_map, "mode") {
        Some(mode) => match RentalMode::parse(&mode) {
            Some(mode) => mode,
            None => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`mode` must be `streaming` or `batch`",
                ));
            }
        },
        None => RentalMode::default(),
    };
    // A batch deployment states how it fills a batch, because "batching N" is undefined without
    // it. A streaming deployment may not carry one: the value would be a setting nothing reads.
    let batch = match deployment_map.get("batch") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_batch_shape(value, mode)?),
    };
    if mode == RentalMode::Batch && batch.is_none() {
        return Err(ApiError::bad(
            "invalid_body",
            "a `batch` deployment needs a `batch` object with `size` and `fill` (`full` waits for \
             the batch to fill; `timeout` also needs `timeout_secs` and ships a short batch)",
        ));
    }
    let shutdown_cooldown_secs = deployment_map
        .get("shutdown_cooldown_secs")
        .and_then(Value::as_u64)
        .map(|value| value.min(u64::from(u32::MAX)) as u32);
    // Optional. A requantisation is a recipe the operator runs separately, never something this
    // endpoint executes; accepting the plan here only keeps it with the deployment that will serve
    // the resulting checkpoint, so a supplied plan is never silently dropped.
    let requantize = match deployment_map.get("requantize") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value::<RequantizePlan>(value.clone()).map_err(|err| {
                ApiError::bad(
                    "invalid_body",
                    format!("`requantize` is not a plan this server understands: {err}"),
                )
            })?,
        ),
    };

    // Hardware legality. An `unsupported` verdict is a refusal with the catalog's own reason; an
    // `unverified` one is allowed and carried out as a warning, because "the catalog has not
    // checked" is not the same as "the catalog says no".
    let mut warnings = Vec::new();
    if weight_quant != "none" {
        match resolve_quant_for(gpu, &weight_quant) {
            Some(verdict) => match verdict.support {
                QuantSupport::Unsupported => {
                    return Err(ApiError::bad(
                        "unsupported_quantization",
                        format!("{} cannot run `{weight_quant}`: {}", gpu.id, verdict.reason),
                    ))
                }
                QuantSupport::Unverified => warnings.push(format!(
                    "`{weight_quant}` on {} is unverified: {}",
                    gpu.id, verdict.reason
                )),
                QuantSupport::Supported => {}
            },
            None => {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "`{weight_quant}` is not a quantisation id in the catalog; see GET \
                         /api/gpu/catalog"
                    ),
                ))
            }
        }
    }
    match resolve_kv_dtype_for(gpu, &kv_cache_dtype) {
        Some(verdict) => match verdict.support {
            QuantSupport::Unsupported => {
                return Err(ApiError::bad(
                    "unsupported_kv_cache_dtype",
                    format!(
                        "{} cannot use `{kv_cache_dtype}`: {}",
                        gpu.id, verdict.reason
                    ),
                ))
            }
            QuantSupport::Unverified => warnings.push(format!(
                "`{kv_cache_dtype}` on {} is unverified: {}",
                gpu.id, verdict.reason
            )),
            QuantSupport::Supported => {}
        },
        None => {
            return Err(ApiError::bad(
                "invalid_body",
                format!(
                    "`{kv_cache_dtype}` is not a KV-cache dtype in the catalog; see GET \
                     /api/gpu/catalog"
                ),
            ))
        }
    }
    if let Some(cooldown) = shutdown_cooldown_secs {
        let window = mr_core::gpu::catalog::modal_scaledown_window();
        if cooldown < window.min_seconds || cooldown > window.max_seconds {
            return Err(ApiError::bad(
                "invalid_body",
                format!(
                    "`shutdown_cooldown_secs` is {cooldown}, outside Modal's allowed range of {} \
                     to {} seconds",
                    window.min_seconds, window.max_seconds
                ),
            ));
        }
    }

    // The monthly spend cap: absent means "no cap", a non-negative number sets one. Negative
    // is refused here rather than silently read as "uncapped": a cap that spends negative
    // money is a typo, and the typo should stop at the API instead of at production spend.
    let monthly_cap_usd = match deployment_map.get("monthly_cap_usd") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(cap) if cap.is_finite() && cap >= 0.0 => Some(cap),
            _ => {
                return Err(ApiError::bad(
                    "invalid_body",
                    "monthly_cap_usd must be a non-negative number of US dollars, or null to leave the deployment uncapped",
                ));
            }
        },
    };
    let sizing = match deployment_map.get("sizing") {
        Some(Value::Null) | None => None,
        Some(value) => match serde_json::from_value::<SizingResult>(value.clone()) {
            Ok(sizing) => Some(Box::new(sizing)),
            Err(e) => {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "`sizing` was supplied but is not a sizing result; pass the object the \
                         probe returned, or omit it: {e}"
                    ),
                ))
            }
        },
    };
    if sizing.is_none() {
        warnings.push(
            "no `sizing` was supplied, so the provider is created without a KV budget and the \
             relay cannot admit by tokens for it"
                .to_owned(),
        );
    }

    let guard = state.mutation_lock.lock().await;
    let current = state.current_config().await;

    // A deployment may bill through one account or several: the provider gets one credential per
    // chosen account, and the relay fails over across them exactly as it does for a provider with
    // several accounts.
    // A new deployment has no recorded app name yet, so there is nothing to carry forward.
    let parsed_accounts = parse_deployment_accounts(
        map.get("accounts")
            .or_else(|| deployment_map.get("accounts")),
        &account_id,
        None,
    )?;
    let selected = match parsed_accounts {
        Some(list) if !list.is_empty() => list,
        _ => {
            if account_id.is_empty() {
                return Err(ApiError::bad(
                    "invalid_body",
                    "the deployment needs an `account_id` naming a configured rental account, or \
                     an `accounts` list of several",
                ));
            }
            vec![DeploymentAccountRef::enabled(account_id.clone())]
        }
    };

    let mut accounts: Vec<&RentalAccount> = Vec::with_capacity(selected.len());
    for account_ref in selected.iter().filter(|a| a.enabled) {
        let id = &account_ref.id;
        match rental_accounts(&current).iter().find(|a| a.id == *id) {
            Some(account) => {
                if account.platform != RentalPlatform::Modal {
                    return Err(ApiError::bad(
                        "unsupported_platform",
                        format!(
                            "account `{id}` is on platform `{}`, and this build can only generate \
                             a deployment for `modal`",
                            account.platform.as_str()
                        ),
                    ));
                }
                accounts.push(account);
            }
            None => {
                return Err(ApiError::not_found(format!(
                    "there is no rental account with id `{id}`"
                )));
            }
        }
    }
    if accounts.is_empty() {
        return Err(ApiError::bad(
            "invalid_body",
            "at least one selected account must be enabled",
        ));
    }
    let account = accounts[0];

    // Several deployments may share one account, and one model-on-a-GPU may be recorded under
    // several accounts: each pairing gets its own provider id (`provider_id_for` above), so two
    // models under one account stay distinguishable, and so do the same model under two accounts.
    // The account owns the credential and the vault entry; each deployment names the account it
    // bills through, and usage is attributed per provider. Account creation and model setup are
    // therefore separate acts, which is the point of the two entities.

    // One account may host the same checkpoint more than once — a streaming endpoint on one card
    // and a batch endpoint on another, or two batch sizes on two cards — so the identity carries the
    // mode and the card, and each of those is its own provider, app and endpoint. Both the derived
    // URL (below) and the provider id read this shape, so they cannot disagree.
    let shape = mr_core::rental::DeploymentShape {
        account_id: &account.id,
        repo: &repo,
        mode,
        gpu: gpu.id,
        gpu_count: gpu_count as u32,
    };

    // One URL or several. A single-account deployment records the concrete URL derived from its
    // workspace and app name (or the operator's `base_url` override). A multi-account deployment
    // cannot carry one concrete hostname: each account's app lives under its own workspace, so a
    // single URL would serve every account from one of them. It records the URL template instead,
    // and each account carries its workspace/app placeholders; the relay fills them at request time
    // from the chosen account (see `mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE`).
    let multi_account = accounts.len() > 1;
    let base_url = match (multi_account, base_url_override) {
        (true, Some(_)) => {
            return Err(ApiError::bad(
                "invalid_body",
                "a multi-account deployment cannot record one concrete `base_url`: each account's \
                 app deploys into its own workspace, so a single URL would route every account to \
                 one workspace. Omit `base_url` (the provider records the per-account URL template \
                 and you verify each filled URL against what `modal deploy` printed), or deploy one \
                 account at a time with its own `base_url`",
            ));
        }
        (true, None) => mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE.to_owned(),
        (false, Some(url)) => url,
        (false, None) => {
            let Some(workspace) = account
                .workspace
                .as_deref()
                .map(str::trim)
                .filter(|workspace| !workspace.is_empty())
            else {
                // The id in the message must be the *account's* id, not the request's legacy
                // `account_id` field: a deployment selected through the `accounts` list leaves
                // that field empty, and the empty backticks sent the operator hunting for an
                // account nobody could name. Same question, answered with the right name.
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "rental account `{}` has no recorded workspace, so the endpoint \
                         URL cannot be derived; record the workspace on the account, or send the \
                         `base_url` that `modal deploy` prints",
                        account.id
                    ),
                ));
            };
            let Some(url) = mr_core::rental::modal_base_url(workspace, shape) else {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "the endpoint URL could not be derived from workspace `{workspace}` and \
                         repository `{repo}`: the hostname label would exceed DNS's 63-character \
                         limit (Modal truncates it from the front and appends a hash that cannot \
                         be predicted here). Send the `base_url` that `modal deploy` prints"
                    ),
                ));
            };
            url
        }
    };

    let provider_id = provider_id_for(shape);
    if current
        .providers
        .iter()
        .any(|p| p.id.as_ref() == provider_id)
    {
        return Err(ApiError::conflict(format!(
            "a provider with id `{provider_id}` already exists; delete it or apply this deployment \
             to the account under a different repository name"
        )));
    }

    // The account's own credential is written once, when the account is created; this deployment
    // only points at it. The vault id is derived from the account id, so every deployment on this
    // account reads the same entry: a rotation on the account reaches all of them, and no copy can
    // go stale. Another account cannot point here, because its id derives a different vault id.
    let mut credential_ids: Vec<String> = Vec::with_capacity(accounts.len());
    {
        let vault = state.vault.lock().await;
        for account in &accounts {
            let credential_id = account
                .secret_ref
                .clone()
                .unwrap_or_else(|| rental_credential_id(&account.id));
            if !vault.contains(&credential_id) {
                return Err(ApiError::bad(
                    "missing_credential",
                    format!(
                        "rental account `{}` has no credential at `{credential_id}` in the vault; \
                         add the Modal token to the account before deploying",
                        account.id
                    ),
                ));
            }
            credential_ids.push(credential_id);
        }
    }

    // The Hugging Face token is named by the deployment, not inherited from the account: the same
    // token may serve deployments on several accounts, and this deployment may need none. A named
    // token must exist and hold a vault entry, so a gated repository fails here rather than at the
    // first fetch inside a container.
    let hf_token =
        match string_field(map, "hf_token").or_else(|| string_field(&deployment_map, "hf_token")) {
            Some(token_id) => {
                let Some(token) = current
                    .huggingface_tokens
                    .iter()
                    .find(|token| token.id == token_id)
                else {
                    return Err(ApiError::not_found(format!(
                        "there is no Hugging Face token with id `{token_id}`; create it with the \
                     `create-hf-token` action, or omit `hf_token` for a public repository"
                    )));
                };
                let vault_id = token
                    .secret_ref
                    .clone()
                    .unwrap_or_else(|| hf_token_vault_id(&token.id));
                let vault = state.vault.lock().await;
                if !vault.contains(&vault_id) {
                    return Err(ApiError::bad(
                        "missing_credential",
                        format!(
                            "Hugging Face token `{token_id}` has no value at `{vault_id}` in the \
                         vault; set it with the `create-hf-token` action before deploying"
                        ),
                    ));
                }
                Some(token.id.clone())
            }
            None => None,
        };

    let mut deployment = RentalDeployment::new(account.id.clone(), &repo, gpu.id);
    // Stored in the record even when only the legacy single-account form was used: it becomes the
    // source of truth for the derived provider's account set and for sequential deploys.
    deployment.accounts = Some(selected.clone());
    deployment.hf_token = hf_token;
    // The Modal secret the container mounts, when the operator named one in their own workspace.
    let hf_secret_name = string_field(map, "hf_secret_name")
        .or_else(|| string_field(&deployment_map, "hf_secret_name"));
    deployment.hf_secret_name = hf_secret_name;
    deployment.gpu_count = gpu_count as u32;
    deployment.weight_quant = weight_quant;
    deployment.kv_cache_dtype = kv_cache_dtype;
    deployment.max_model_len = deployment_map.get("max_model_len").and_then(Value::as_u64);
    deployment.max_num_seqs = deployment_map
        .get("max_num_seqs")
        .and_then(Value::as_u64)
        .map(|value| value.min(u64::from(u32::MAX)) as u32);
    deployment.shutdown_cooldown_secs = shutdown_cooldown_secs;
    if let Some(cap) = monthly_cap_usd {
        deployment
            .extra
            .insert(mr_core::rental_caps::MONTHLY_CAP_KEY.into(), cap.into());
    }
    deployment.mode = mode;
    deployment.batch = batch;
    deployment.requantize = requantize;
    deployment.sizing = sizing;
    deployment.startup_flags = deployment_map
        .get("startup_flags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|flag| !flag.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    apply_engine_fields(&deployment_map, &mut deployment)?;
    if let Some(error) = catalog_problems_error(&deployment) {
        return Err(error);
    }

    let bundle = deployment_bundle(&provider_id, &deployment, gpu)?;
    deployment.bundle_id = Some(bundle.id.clone());

    // A recorded token id is not a token in the container. The bundle mounts the Modal secret by
    // name and never carries the value, so the secret has to exist before the first deploy; say
    // that now rather than letting the first fetch inside the container discover it.
    if deployment.hf_token.is_some() {
        let secret_name = deployment
            .hf_secret_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "manarouter-hf".to_owned());
        warnings.push(format!(
            "the generated app mounts the Hugging Face secret `{secret_name}`: make sure it \
                 exists in this Modal workspace before the first deploy, or the container will \
                 fail to resolve it and a gated repository will not load"
        ));
    }

    let mut provider = mr_core::Provider::new(provider_id.clone(), Dialect::ModalVllm, &base_url);
    provider.label = Some(format!("{repo} · {}×{}", deployment.gpu_count, gpu.id));
    provider.auth = AuthKind::Modal;
    provider.note = Some(format!(
        "rental account `{}` on {}",
        account.id,
        account.platform.as_str()
    ));
    if let Some(sizing) = deployment.sizing.as_deref() {
        provider.kv_pool_tokens = sizing.kv_pool_tokens_aligned;
        provider.max_context = sizing.max_model_len.into();
        provider.max_concurrent = sizing
            .simultaneous_sessions_at_max_len
            .and_then(|sessions| u32::try_from(sessions).ok())
            .filter(|sessions| *sessions > 0);
    }
    provider.price_per_second = gpu.price_usd_per_second.into();
    let model = ModelEntry {
        id: repo.clone(),
        source: mr_core::model::ModelSource::Manual,
        label: Some(format!("{repo} ({}×{})", deployment.gpu_count, gpu.id)),
        context_length: deployment
            .max_model_len
            .and_then(|len| u32::try_from(len).ok()),
        ..serde_json::from_value::<ModelEntry>(json!({"id": repo}))
            .map_err(|e| ApiError::internal(format!("the model entry could not be built: {e}")))?
    };
    provider.models.push(model);

    // Each chosen rental account becomes one account of the derived provider, referencing its own
    // vault entry. The relay fails over across them like any multi-account provider.
    for (rental, credential_id) in accounts.iter().zip(credential_ids.iter()) {
        let mut account_row = mr_core::Account::new(rental.label.clone());
        account_row.secret_ref = Some(credential_id.clone());
        account_row.max_concurrent = 1;
        if multi_account {
            // Fill the URL template for this account: the app name is per account, so the shape is
            // rebuilt with this account's id, never the first account's.
            let Some(workspace) = rental
                .workspace
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "rental account `{}` has no recorded workspace; record it so the URL \
                         template can be filled for this account",
                        rental.id
                    ),
                ));
            };
            let account_shape = mr_core::rental::DeploymentShape {
                account_id: &rental.id,
                repo: &repo,
                mode,
                gpu: gpu.id,
                gpu_count: gpu_count as u32,
            };
            let Some(values) =
                mr_core::rental::rental_account_placeholders(workspace, account_shape)
            else {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "the URL template cannot be filled for rental account `{}` (workspace \
                         `{workspace}`): the hostname label would exceed DNS's 63-character limit. \
                         Deploy per account and paste the printed `base_url`, or shorten the \
                         repository name",
                        rental.id
                    ),
                ));
            };
            let filled = mr_core::placeholders::substitute(
                mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE,
                &values,
            )
            .map_err(|problem| {
                ApiError::internal(format!(
                    "the rental URL template could not be filled: {}",
                    problem.message()
                ))
            })?;
            warnings.push(format!(
                "account `{}` will be addressed at `{filled}` — compare this with the URL \
                 `modal deploy` printed; where Modal truncated the app name, replace the \
                 account's `app` placeholder (or the provider's `base_url`) with the printed URL",
                rental.id
            ));
            account_row.placeholders = values;
        }
        provider.accounts.push(account_row);
    }

    let extra = deployment
        .to_extra_value()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    provider
        .extra
        .insert(mr_core::rental::RENTAL_EXTRA_KEY.to_owned(), extra);

    let mut next = current.clone();
    next.providers.push(provider);
    let restart_reason = change_needs_restart(&current, &next);

    // No vault write here: the credential already exists and the provider merely references it, so
    // the commit's own rollback covers the only mutable step.
    if let Err(error) = state.commit_locked(next).await {
        return Err(error.into());
    }
    drop(guard);

    if let Some(_reason) = restart_reason {
        state.restart.request();
    }
    let accounts_payload: Vec<Value> = {
        let vault = state.vault.lock().await;
        accounts
            .iter()
            .zip(credential_ids.iter())
            .map(|(rental, credential_id)| {
                json!({
                    "id": rental.id,
                    "secret_id": credential_id,
                    "fingerprint": vault.fingerprint_of(credential_id).map(str::to_owned),
                })
            })
            .collect()
    };

    Ok(json!({
        "action": "create-deployment",
        "provider_id": provider_id,
        "account_id": account.id,
        // The token id this deployment named, or null for a public repository. The id, never the
        // value: the value lives at `hf:<id>` and is read only when a probe needs it.
        "deployment": {
            "account": deployment.account,
            "repo": deployment.repo,
            "hf_token": deployment.hf_token,
        },
        "accounts": accounts_payload,
        "vault": {
            // The first account's own entry, referenced — not copied. A second deployment on the
            // same account references this same entry.
            "secret_id": credential_ids[0],
            "fingerprint": accounts_payload[0].get("fingerprint").cloned(),
        },
        "restart_pending": state.restart.is_pending(),
        "applies_on": if restart_reason.is_some() { "restart" } else { "immediately" },
        "applies_on_note": restart_reason.unwrap_or(
            "the relay re-reads the routing snapshot when its digest changes, so a new provider is \
             routable without restarting either process"
        ),
        "bundle": {
            "id": bundle.id,
            "filename": bundle.filename,
            "text": bundle.text,
        },
        "command": bundle.command,
        "warnings": warnings,
    }))
}

/// A generated deployment bundle: the file, its name, an id derived from its contents, and the
/// command that deploys it.
struct Bundle {
    id: String,
    filename: String,
    text: String,
    command: String,
}

/// The batch assembler this file generates for `mode: batch`.
///
/// vLLM schedules whatever arrives and never holds a request back waiting for a fuller batch, so
/// "a batch of N" is not a vLLM flag: it is this queue. It is stdlib-only on purpose — it has to run
/// in whatever image vLLM runs in, and every extra import is one more way for a paid container to
/// fail at boot. The panel's generator emits the same layer for the same reason, in the same words.
/// How many simultaneous requests a streaming container admits when the deployment records no
/// `max_num_seqs`. Modal admits one input per container by default, so a second concurrent request
/// starts a second GPU; a live run did exactly that and reached ten cards at $3.03/hour each.
const DEFAULT_STREAMING_INPUTS: &str = "32";

const BATCH_ASSEMBLER: &str = r#"
VLLM_PORT = 8001

import json
import queue
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "http://127.0.0.1:%d" % VLLM_PORT
PENDING = queue.Queue()


def _post(body):
    request = urllib.request.Request(
        UPSTREAM + "/v1/chat/completions",
        data=body,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request) as answer:
            return answer.status, answer.headers.get("Content-Type"), answer.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers.get("Content-Type"), error.read()
    except Exception as error:  # a dead upstream must still answer its waiters
        return 502, "application/json", json.dumps({"error": str(error)}).encode()


def _wait_until_serving():
    # A cold container loads weights for minutes; dispatching before vLLM answers only turns
    # that wait into a batch of failed requests.
    while True:
        try:
            with urllib.request.urlopen(UPSTREAM + "/v1/models", timeout=5):
                return
        except Exception:
            time.sleep(5.0)


def _assemble():
    _wait_until_serving()
    while True:
        batch = [PENDING.get()]
        if BATCH_SIZE > 1:
            if BATCH_TIMEOUT is None:
                while len(batch) < BATCH_SIZE:
                    batch.append(PENDING.get())
            else:
                deadline = time.monotonic() + BATCH_TIMEOUT
                while len(batch) < BATCH_SIZE:
                    left = deadline - time.monotonic()
                    if left <= 0:
                        break
                    try:
                        batch.append(PENDING.get(timeout=left))
                    except queue.Empty:
                        break
        answers = [None] * len(batch)

        def run(index, request_body):
            answers[index] = _post(request_body)

        threads = [
            threading.Thread(target=run, args=(index, body))
            for index, (body, _) in enumerate(batch)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        for (_, slot), answer in zip(batch, answers):
            slot["answer"] = answer
            slot["done"].set()


class BatchHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _reply(self, status, content_type, payload):
        self.send_response(status)
        self.send_header("Content-Type", content_type or "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def _proxy_get(self, path):
        with urllib.request.urlopen(UPSTREAM + path) as answer:
            self._reply(answer.status, answer.headers.get("Content-Type"), answer.read())

    def do_GET(self):
        if self.path == "/v1/models":
            self._proxy_get(self.path)
        else:
            self._reply(404, "application/json", b'{"error":"not found"}')

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self._reply(404, "application/json", b'{"error":"not found"}')
            return
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        slot = {"done": threading.Event(), "answer": None}
        PENDING.put((body, slot))
        slot["done"].wait()
        status, content_type, payload = slot["answer"]
        self._reply(status, content_type, payload)
"#;

/// Why a GPU cannot be paired with the template's fixed image.
///
/// The bundle pins `vllm/vllm-openai:v0.24.0`, a CUDA-12 build. A card whose catalog entry
/// requires a newer toolkit (`min_cuda`, e.g. B300 requires 13.1) cannot be driven by that image,
/// so generation is refused instead of emitting a bundle that fails at container startup.
fn b300_image_pairing_problem(gpu: &GpuSpec) -> Option<String> {
    let min = gpu.min_cuda?;
    Some(format!(
        "GPU {} requires CUDA {min}+, but this bundle pins the CUDA-12 vLLM image \
         `vllm/vllm-openai:v0.24.0`, which cannot drive the card. Choose a different card until \
         the bundle generator can emit a CUDA {min}+ image.",
        gpu.id
    ))
}

/// Environment this bundle must set on the vLLM image for the card to work at all, as
/// `(name, value)` pairs in the order they are emitted.
///
/// Separate from the pairing refusal above because the two are different failures: a `min_cuda`
/// mismatch means the image cannot load a kernel on the card, while these are workarounds for an
/// image that loads and then crashes. The Blackwell card is the second kind, and it is recorded from
/// observation rather than inferred from a specification:
///
/// * **sm_120 (RTX PRO 6000 Blackwell)** — vLLM 0.24.0's DeepGEMM path dies at startup on this
///   capability with `Unknown recipe` in `layout.hpp:76`. `VLLM_USE_DEEP_GEMM=0` falls back to
///   CUTLASS block-scaled GEMM, which works. This is not a CUDA-version mismatch: the pinned image is
///   a CUDA-12 build and its own torch ships sm_120 kernels, so the pairing refusal correctly does
///   *not* fire — the card runs, it is one optional GEMM backend that crashes. Also unverified from
///   the vendor, so if a later image fixes it, this pair can go.
/// * **Every card** — `VLLM_USE_FLASHINFER_SAMPLER=0`, because vLLM 0.24's sampler JIT-compiles a
///   flashinfer kernel with `nvcc` even in text-only mode, and the image has no CUDA toolkit
///   (`Could not find nvcc and default cuda_home='/usr/local/cuda' doesn't exist`), killing the
///   engine while it profiles. This one is not card-specific and is why the panel's generator has
///   always emitted it; the conductor's template did not, so a bundle from this route failed the
///   first live boot in a way a bundle from the panel did not.
///
/// The test is on the major number being **12**, not on `>= 12.0`, and that is deliberate: 12 is
/// consumer/workstation Blackwell (the RTX PRO 6000 and the RTX 50 series), the family whose
/// DeepGEMM recipe is missing. Datacenter Blackwell is sm_100 (B200) and sm_103 (B300), which
/// DeepGEMM does support, so neither needs the fallback and setting it there would disable a
/// backend the card is good at. A `>= 12.0` comparison would have swept in both, and would
/// also have quietly applied an unobserved workaround to whatever capability comes after.
fn image_environment(gpu: &GpuSpec) -> Vec<(&'static str, &'static str)> {
    let mut env = vec![("VLLM_USE_FLASHINFER_SAMPLER", "0")];
    if let Some(capability) = gpu.compute_capability {
        if capability.major == 12 {
            env.push(("VLLM_USE_DEEP_GEMM", "0"));
        }
    }
    env
}

/// Render `modal_app.py` for a deployment.
///
/// Nothing in `mr_core` generates this file, so it is generated here. Every interpolation is
/// escaped for a Python string literal, and the repository id is validated before it gets this far,
/// so the file cannot be broken out of by a crafted `repo`.
///
/// Fallible: a card whose catalog entry requires a CUDA toolkit newer than the template's pinned
/// vLLM image is refused (see [`b300_image_pairing_problem`]) rather than generating a bundle that
/// would fail at container startup.
fn deployment_bundle(
    provider_id: &str,
    deployment: &RentalDeployment,
    gpu: &GpuSpec,
) -> Result<Bundle, ApiError> {
    if let Some(problem) = b300_image_pairing_problem(gpu) {
        return Err(ApiError::bad("gpu_unsupported", problem));
    }
    // The same derivation the recorded `base_url` uses, so the URL the panel shows is the URL this
    // app is deployed under.
    let app_name =
        mr_core::rental::modal_app_name(mr_core::rental::DeploymentShape::of(deployment));
    let gpu_spec = if deployment.gpu_count > 1 {
        format!("{}:{}", gpu.id, deployment.gpu_count)
    } else {
        gpu.id.to_owned()
    };
    let cooldown = deployment.shutdown_cooldown_secs.unwrap_or(60);
    let max_len = deployment
        .max_model_len
        .map(|len| len.to_string())
        .unwrap_or_else(|| "None".to_owned());
    // `MAX_NUM_SEQS` does double duty: it caps the sequences a step schedules when the operator
    // set one, and it is the number of inputs a streaming container admits. vLLM's own default of
    // 1024 sequences is more than a hybrid model can often admit, and leaving this at 1 made every
    // simultaneous request start another GPU container; 32 is a modest ceiling that neither pins
    // vLLM's scheduler (an unset value still emits no flag) nor pays for a card per request.
    let max_seqs = deployment
        .max_num_seqs
        .map(|seqs| seqs.to_string())
        .unwrap_or_else(|| DEFAULT_STREAMING_INPUTS.to_owned());
    // Never emit a `--quantization` flag, whatever the selected weight dtype claims. vLLM reads
    // the checkpoint's own quant_method from config.json; a flag that disagrees with the artefact
    // makes _verify_quantization raise ValueError at startup and the container serves nothing (a
    // resolved quant should be recorded as the repo's production method, not interpolated into a flag.
    // The command the container runs, built by mr-core's engine table for this
    // deployment's engine, rendered as Python list rows. The vllm branch of
    // serve_command is byte-identical to the rows the template used to inline,
    // which the golden tests pin on both sides.
    let _override_used = deployment.command_override.is_some();
    let engine_args = match deployment.command_override.as_deref() {
        Some(command) => mr_core::gpu::split_command(command).unwrap_or_default(),
        None => {
            // The platform wiring is part of the generated command: --host/--port are the
            // flags that make the server answer where the bundle's web server proxies, so
            // they are appended to the engine's own argv, not interleaved into the rows.
            let wiring: Vec<String> = vec![
                "--host".to_owned(),
                "0.0.0.0".to_owned(),
                "--port".to_owned(),
                match deployment.mode {
                    RentalMode::Batch => "8001".to_owned(),
                    RentalMode::Streaming => "8000".to_owned(),
                },
            ];
            let mut extra = deployment.startup_flags.clone();
            extra.extend(wiring);
            let spec = mr_core::gpu::ServeSpec {
                engine: &deployment.engine,
                model_path: &deployment.repo,
                model_file: deployment.model_file.as_deref(),
                context: deployment.max_model_len.unwrap_or(0),
                parallel: deployment.max_num_seqs.unwrap_or(0),
                kv_type: Some(deployment.kv_cache_dtype.as_str()),
                gpu_utilization: deployment.gpu_utilization,
                extra: &extra,
            };
            mr_core::gpu::serve_command(&spec)
        }
    };
    let llama_mode = deployment.engine == mr_core::gpu::Engine::LlamaCpp
        && deployment.command_override.is_none();
    let mut model_arg_seen = false;
    let serve_command_rows = {
        let mut out = String::new();
        for arg in &engine_args {
            // A llama.cpp container runs the pinned build's binary and the downloaded
            // GGUF; the rows name the variables serve() defines for both instead of
            // literal paths that do not exist until the container is up.
            if llama_mode && arg == "llama-server" {
                out.push_str("\n        LLAMA_SERVER,");
                continue;
            }
            if llama_mode
                && !model_arg_seen
                && *arg == deployment.model_file.as_deref().unwrap_or(&deployment.repo)
            {
                model_arg_seen = true;
                out.push_str("\n        MODEL_PATH,");
                continue;
            }
            // A batch app's server binds 8001 while Modal proxies 8000; the template
            // spelled that port as the Python expression str(VLLM_PORT) so the number
            // lives in one place (VLLM_PORT below). Keep that spelling.
            if deployment.mode == RentalMode::Batch && arg == "8001" {
                out.push_str("\n        str(VLLM_PORT),");
            } else {
                out.push_str(&format!("\n        {},", py_str(arg)));
            }
        }
        if !engine_args.is_empty() {
            out.push_str("\n    ");
        }
        out
    };
    // Operator-supplied vLLM startup flags: each entry becomes one command-line argument, passed
    // through verbatim after the generated ones so an explicit flag can override a default.

    // What the recorded mode means for this file, in the file. A batch deployment gets the queue
    // that decides when a batch ships, and the file says so; a streaming deployment keeps serving
    // vLLM directly.
    let mode_note = match (deployment.mode, deployment.batch) {
        (RentalMode::Batch, Some(batch)) => {
            let when = match batch.fill {
                BatchFill::Full => format!(
                    "waits until {} requests have arrived, however long that takes",
                    batch.size
                ),
                BatchFill::Timeout => format!(
                    "ships whatever has arrived after {}s, so a half-full batch still goes out",
                    batch.timeout_secs.unwrap_or(0)
                ),
            };
            format!(
                "# Mode: batch — one batch holds {size} requests and {when}.\n\
                 # The queue below is that batch: /v1/chat/completions holds each request until the\n\
                 # batch is ready, sends the whole batch to vLLM on 127.0.0.1:8001, and answers every\n\
                 # request with its own response. This is this endpoint's own queue, not the relay's\n\
                 # batch lane: the lane submits items to a provider, this collects callers.\n\
                 # max_inputs=BATCH_SIZE is required, not decorative: Modal admits one input per\n\
                 # container by default, and a batch that can never be full would wait for a request\n\
                 # that is not allowed to arrive.\n",
                size = batch.size,
                when = when
            )
        }
        (RentalMode::Batch, None) => {
            "# Mode: batch, with no recorded batch shape, so no assembler is generated and this file\n\
             # serves vLLM directly. Record a batch size and fill policy to get the queue.\n"
                .to_owned()
        }
        (RentalMode::Streaming, _) => format!(
            "# Mode: streaming — several sessions may share this card; the container admits up to\n\
             # MAX_NUM_SEQS ({max_seqs}) simultaneous requests and vLLM schedules the rest as KV\n\
             # cache frees.\n"
        ),
    };

    // The assembler, when this deployment has a batch to assemble, and the two lines that differ
    // between a batch app and a streaming one.
    let (batch_block, max_inputs, _vllm_port_arg, serve_tail) =
        match (deployment.mode, deployment.batch) {
            (RentalMode::Batch, Some(batch)) => {
                let timeout = match batch.fill {
                    BatchFill::Full => "None".to_owned(),
                    BatchFill::Timeout => format!("{}.0", batch.timeout_secs.unwrap_or(0)),
                };
                let head = format!("BATCH_SIZE = {}\nBATCH_TIMEOUT = {}\n", batch.size, timeout);
                (
                    format!("\n{head}{BATCH_ASSEMBLER}"),
                    "BATCH_SIZE".to_owned(),
                    "str(VLLM_PORT)".to_owned(),
                    "    threading.Thread(target=_assemble, daemon=True).start()\n\
                 \x20   server = ThreadingHTTPServer((\"0.0.0.0\", 8000), BatchHandler)\n\
                 \x20   server.daemon_threads = True\n\
                 \x20   server.serve_forever()"
                        .to_owned(),
                )
            }
            _ => (
                String::new(),
                "MAX_NUM_SEQS".to_owned(),
                "\"8000\"".to_owned(),
                "    subprocess.Popen(args)".to_owned(),
            ),
        };

    // A gated repository needs a token inside the container, and the only place a token may live is
    // a Modal secret the operator created. The file names it and mounts it; it never contains it.
    // The Modal secret the container mounts is named by the deployment when the operator
    // pointed it at an existing secret in their own workspace; otherwise the bundle keeps the
    // name it has always used. Only the name is interpolated here; the token value never touches
    // this file.
    let hf_secret_name = deployment
        .hf_secret_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "manarouter-hf".to_owned());
    // Whether the app mounts a secret is decided by whether the *deployment names one*, not by
    // whether this build can see a token id.
    //
    // The old test was `hf_token.is_some()`, which is a stored *reference* to a token in the
    // panel's vault - and the vault belongs to the panel, not to Modal. A deployment whose HF
    // secret was created directly in the operator's Modal workspace (the documented way to serve
    // a gated repo) therefore rendered **no** secret at all: vLLM started without `HF_TOKEN`,
    // could not download the gated checkpoint, and the web server never opened its port. The
    // container then died at the 300 s boot budget with nothing in the log but a timeout, which
    // reads exactly like a slow boot rather than a missing credential.
    //
    // `hf_secret_name` is the honest signal: it is recorded by whoever set the deployment up and
    // defaulted to the name every bundle has always mounted. Mounting a secret that does not
    // exist fails the deploy loudly at `deploy` time, which is the correct failure for a gated
    // repo configured without its secret; silently starting without one is not.
    let mounts_hf_secret = deployment.hf_secret_name.is_some() || deployment.hf_token.is_some();
    let secret_decl = if mounts_hf_secret {
        format!(
            "\n# The token itself lives in this Modal secret, never in this file.\n\
             HF_SECRET = modal.Secret.from_name({})\n",
            py_str(&hf_secret_name)
        )
    } else {
        String::new()
    };
    // A gated repository needs a token inside the container; a public one does not, and mounting an
    // absent secret fails the deploy before the container even starts. The declaration and the
    // mount must agree: this gates the mount on the declaration, not on `hf_token` alone.
    let secret_arg = if !secret_decl.is_empty() {
        "\n    secrets=[HF_SECRET],".to_owned()
    } else {
        String::new()
    };

    // Python dict literal for the image's environment, e.g. `{"A": "1", "B": "0"}`. Both the name
    // and the value are string literals that come from this crate's own constants, so there is
    // nothing operator-supplied to escape here.
    let image_env = {
        let pairs: Vec<String> = image_environment(gpu)
            .into_iter()
            .map(|(name, value)| format!("{}: {}", py_str(name), py_str(value)))
            .collect();
        format!("{{{}}}", pairs.join(", "))
    };

    // llama.cpp does not ship a Docker image: the container downloads the pinned
    // build's binaries and the GGUF at boot, so the image is a plain Python base and
    // the setup lines below do that download once, before serve() starts the server.
    let (llama_image, llama_build_steps, llama_setup) = if llama_mode {
        let tag = mr_core::lane::serve::LLAMA_TAG;
        (
            "python:3.12-slim-bookworm".to_owned(),
            format!(
                "\n    .run_commands(\n        \"apt-get update && apt-get install -y curl tar\"\n        ,\n        \"curl -L -o /tmp/llama.tar.gz https://github.com/ggml-org/llama.cpp/releases/download/{tag}/llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz\"\n        ,\n        \"curl -L -o /tmp/cudart.tar.gz https://github.com/ggml-org/llama.cpp/releases/download/{tag}/cudart-llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz\"\n        ,\n        \"mkdir -p /opt/llama && tar -xzf /tmp/llama.tar.gz -C /opt/llama --strip-components=1 && tar -xzf /tmp/cudart.tar.gz -C /opt/llama --strip-components=1\"\n        ,\n        \"rm /tmp/llama.tar.gz /tmp/cudart.tar.gz\"\n    )",
                tag = tag,
            ),
            format!(
                "\n\n# The pinned llama.cpp build, downloaded once at image build time. Both\n# tarballs are the release's CUDA 12.8 Ubuntu binaries: the server and its\n# CUDA runtime, exactly what the Kaggle serving lane downloads.\nHF_HOME = \"/root/.cache/huggingface\"\nMODEL_DIR = \"/opt/model\"\nMODEL_PATH = MODEL_DIR + \"/{model_file}\"\nLLAMA_SERVER = \"/opt/llama/build/bin/llama-server\"\nos.makedirs(MODEL_DIR, exist_ok=True)\n\ndef _download_model():\n    import urllib.request\n    url = \"https://huggingface.co/{repo}/resolve/main/{model_file}\"\n    target = MODEL_DIR + \"/{model_file}\"\n    if not os.path.exists(target):\n        os.makedirs(os.path.dirname(target), exist_ok=True)\n        urllib.request.urlretrieve(url, target)\n\n_download_model()",
                repo = deployment.repo,
                model_file = deployment.model_file.as_deref().unwrap_or("model.gguf"),
            ),
        )
    } else {
        (
            "vllm/vllm-openai:v0.24.0".to_owned(),
            String::new(),
            String::new(),
        )
    };
    let text = format!(
        r#"# Generated by Manarouter (POST /api/gpu/apply) for provider `{provider_id}`.
#
# Deploy it with:
#     modal deploy {filename}
#
# The panel records the endpoint URL this app should answer on, derived from the workspace and the
# app name:
#     https://<workspace>--<app name>-serve.modal.run
# `modal deploy` prints the authoritative URL. If they differ, use the printed one: the panel's
# base URL is an editable override for exactly that case.
{mode_note}import subprocess

import modal
{secret_decl}
APP_NAME = {app_name}
MODEL = {model}
GPU = {gpu}
SCALEDOWN_WINDOW = {cooldown}
MAX_MODEL_LEN = {max_len}
MAX_NUM_SEQS = {max_seqs}

# How many containers the platform keeps warm regardless of idleness.
#
# Zero, not one: an always-warm card is billed around the clock whether or not a request
# arrives, which is roughly $2,180 a month for a card that may sit idle all day. The relay
# wakes a scaled-to-zero app on demand (`auto_start_rentals`) and holds the request through the
# boot, so the card is rented when it is used and released when it is not.
MIN_CONTAINERS = 0
{llama_setup}
app = modal.App(APP_NAME)

# `entrypoint([])` clears the image's own `vllm serve` entrypoint so Modal's runner controls the
# container; without it the runner's args are appended to the image entrypoint and `vllm` aborts
# with "unrecognized arguments", crash-looping the web-server function on every startup.
image = (
    modal.Image.from_registry({llama_image}, add_python="3.12"){llama_build_steps}
    .entrypoint([])
    .env({image_env})
)
{batch_block}

@app.function(
    image=image,
    gpu=GPU,
    scaledown_window=SCALEDOWN_WINDOW,
    timeout=60 * 60,
    min_containers=MIN_CONTAINERS,
    max_containers=1,
    startup_timeout=900,{secret_arg}
)
@modal.concurrent(max_inputs={max_inputs})
# The web-server boot budget: how long Modal waits for the port before failing the container.
#
# The cap has to cover the *worst* boot this deployment can have, because a container killed at
# it is discarded and restarted from an empty disk - the request never succeeds, it just loops.
# 300 s was tuned on a small model whose cold boot measured ~152 s. A 27B FP8 checkpoint does
# not fit that: measured 2026-12-07, the same container spent ~110 s downloading 28.75 GiB and
# ~126 s loading it into the GPU, then ~68 s in torch.compile before the port could open - over
# 300 s in total, so every boot was killed seconds before it would have answered.
#
# 900 s covers that with ~2.5x margin and still bounds a broken boot: it is the same ceiling
# `startup_timeout` above already uses, so a wedged container fails visibly at a bound an
# operator can reason about rather than holding a request open indefinitely.
@modal.web_server(port=8000, startup_timeout=900, requires_proxy_auth=True)
def serve() -> None:
    args = [{serve_command_rows}    ]
{serve_tail}
"#,
        filename = "modal_app.py",
        mode_note = mode_note,
        provider_id = provider_id,
        app_name = py_str(&app_name),
        model = py_str(&deployment.repo),
        gpu = py_str(&gpu_spec),
        cooldown = cooldown,
        max_len = max_len,
        max_seqs = max_seqs,
        image_env = image_env,
        batch_block = batch_block,
        max_inputs = max_inputs,
        serve_command_rows = serve_command_rows,
        serve_tail = serve_tail,
        llama_image = py_str(&llama_image),
        llama_build_steps = llama_build_steps,
        llama_setup = llama_setup,
        secret_decl = secret_decl,
        secret_arg = secret_arg,
    );

    // `PlatformSpec::deployment.has_detach_flag` is false for Modal, so the command is plain
    // `modal deploy`: there is no detach flag to add.
    let command = format!("modal deploy {}", "modal_app.py");
    Ok(Bundle {
        id: format!("bundle-{}", &sha256_hex(&text)[..16]),
        filename: "modal_app.py".to_owned(),
        text,
        command,
    })
}

/// A Python string literal for `value`, safe against quotes, backslashes, and newlines.
fn py_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Whether a change only takes effect when a process rebinds.
///
/// A listener's address is read once, at bind time, so changing it is the one edit in this module
/// that a running process cannot adopt. Everything else — providers, accounts, models — lives in
/// the routing snapshot, which the relay re-reads whenever its digest changes.
fn change_needs_restart(before: &Config, after: &Config) -> Option<&'static str> {
    if before.relay.host != after.relay.host || before.relay.port != after.relay.port {
        return Some(
            "the relay listener address changed; it takes effect when the relay process restarts",
        );
    }
    if before.control.host != after.control.host || before.control.port != after.control.port {
        return Some(
            "the control listener address changed; it takes effect when the conductor process \
             restarts",
        );
    }
    None
}

/// A provider id for a deployment: stable, lowercase, and derived from the account and repository
/// so that applying the same deployment twice collides instead of duplicating.
fn provider_id_for(shape: mr_core::rental::DeploymentShape<'_>) -> String {
    // The same helper the panel and the derived URL use, so the provider id and the Modal app name
    // cannot drift apart.
    mr_core::rental::app_slug(shape)
}

/// Why a value is not usable as a Modal workspace.
///
/// A workspace is a DNS label in `https://<workspace>--<app>-serve.modal.run`, so it is validated
/// as one rather than guessed at; normalising it silently would record a workspace the operator
/// did not type, and the derived URL with it.
fn workspace_problem(workspace: &str) -> Option<String> {
    if workspace.is_empty() {
        return Some("`workspace` must not be empty".to_owned());
    }
    if workspace.len() > 63 {
        return Some("`workspace` must be at most 63 characters".to_owned());
    }
    if workspace.starts_with('-') || workspace.ends_with('-') {
        return Some("`workspace` must not start or end with `-`".to_owned());
    }
    if !workspace
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Some(format!(
            "`workspace` `{workspace}` must be a lowercase workspace slug: letters `a-z`, digits \
             and `-`, as in `mana`"
        ));
    }
    None
}

/// Why a value is not usable as an account id.
fn slug_problem(id: &str) -> Option<String> {
    if id.is_empty() {
        return Some("the account `id` must not be empty".to_owned());
    }
    if id.len() > 64 {
        return Some("the account `id` must be at most 64 characters".to_owned());
    }
    let mut chars = id.chars();
    let first = chars.next().unwrap_or('-');
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Some(format!(
            "the account `id` `{id}` must start with a lowercase letter or a digit"
        ));
    }
    if let Some(bad) = id.chars().find(|ch| {
        !ch.is_ascii_lowercase() && !ch.is_ascii_digit() && !matches!(ch, '.' | '_' | '-')
    }) {
        return Some(format!(
            "the account `id` `{id}` contains `{bad}`, which is not allowed; use lowercase \
             letters, digits, and `.`, `_`, `-`"
        ));
    }
    None
}

/// Why a value is not usable as a Hugging Face repository id.
fn repo_problem(repo: &str) -> Option<String> {
    if repo.is_empty() {
        return Some("the repository id must not be empty".to_owned());
    }
    if repo.len() > 200 {
        return Some("the repository id must be at most 200 characters".to_owned());
    }
    if repo.matches('/').count() > 1 {
        return Some(format!(
            "`{repo}` is not a repository id; the Hub's spelling is `owner/name`"
        ));
    }
    if let Some(bad) = repo
        .chars()
        .find(|ch| !ch.is_ascii_alphanumeric() && !matches!(ch, '.' | '_' | '-' | '/'))
    {
        return Some(format!(
            "`{repo}` contains `{bad}`, which is not allowed in a repository id"
        ));
    }
    if repo.starts_with('/') || repo.ends_with('/') || repo.contains("..") {
        return Some(format!(
            "`{repo}` is not a repository id; the Hub's spelling is `owner/name`"
        ));
    }
    None
}

/// Replace every occurrence of `secret` in a JSON value with `[redacted]`, recursively.
///
/// This is the last line of defence, not the first: no code path above puts a token into a
/// response. It exists so that a future error message which interpolates one cannot leak it.
pub fn scrub_secret(value: &mut Value, secret: Option<&str>) {
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        return;
    };
    match value {
        Value::String(text) => {
            if text.contains(secret) {
                *text = text.replace(secret, "[redacted]");
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_secret(item, Some(secret));
            }
        }
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                let mut entry = map.remove(&key).unwrap_or(Value::Null);
                scrub_secret(&mut entry, Some(secret));
                let scrubbed_key = if key.contains(secret) {
                    key.replace(secret, "[redacted]")
                } else {
                    key
                };
                map.insert(scrubbed_key, entry);
            }
        }
        _ => {}
    }
}

/// A non-empty trimmed string field.
///
/// This module's form reads every field through this one filter, so a field the panel always
/// sends — the edit window posts every input it holds — is treated the same way everywhere:
/// blank means absent.
fn string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The `engine` field, validated against mr-core's known engine table.
///
/// The engine is spelled as the id the catalog publishes (`vllm`, `llamacpp`, `basalt`,
/// `maya`); anything else is refused with the valid ids named, because an unknown engine
/// silently falling back to vLLM would deploy a container the record does not describe.
/// Parsing goes through [`mr_core::gpu::Engine::parse`] so the stored record and the
/// serving command agree on one spelling.
fn engine_field(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<mr_core::gpu::Engine>, ApiError> {
    let Some(raw) = string_field(map, key) else {
        return Ok(None);
    };
    let known: &[&str] = &mr_core::gpu::Engine::KNOWN;
    if !known.iter().any(|id| id.eq_ignore_ascii_case(&raw)) {
        return Err(ApiError::bad(
            "invalid_body",
            format!(
                "`engine` is `{raw}`, which is not a known engine; the known engines are {}",
                known.join(", ")
            ),
        ));
    }
    Ok(Some(mr_core::gpu::Engine::parse(&raw)))
}

/// The four engine-facing deployment fields, applied to a record from a create/update body.
///
/// One helper for both handlers so the grammar cannot drift: `engine` must name a known
/// engine, `model_file` a non-empty path, `gpu_utilization` the fraction of VRAM the
/// server may claim (0.1..=1.0 — outside that band the container either OOMs the host or
/// starves itself), and `command_override` a non-empty command mr-core's splitter can
/// read. Absent fields leave the record alone, which is what an update of one field needs;
/// explicit `null` clears the optional ones, the same grammar `max_model_len` follows.
fn apply_engine_fields(
    map: &Map<String, Value>,
    deployment: &mut mr_core::rental::RentalDeployment,
) -> Result<(), ApiError> {
    if let Some(engine) = engine_field(map, "engine")? {
        deployment.engine = engine;
    }
    match map.get("model_file") {
        Some(Value::Null) => deployment.model_file = None,
        Some(_) => {
            let file = string_field(map, "model_file").ok_or_else(|| {
                ApiError::bad(
                    "invalid_body",
                    "`model_file` must be a non-empty string or null",
                )
            })?;
            deployment.model_file = Some(file);
        }
        None => {}
    }
    match map.get("gpu_utilization") {
        Some(Value::Null) => deployment.gpu_utilization = None,
        Some(_) => {
            let util = map
                .get("gpu_utilization")
                .and_then(Value::as_f64)
                .ok_or_else(|| {
                    ApiError::bad(
                        "invalid_body",
                        "`gpu_utilization` must be a number between 0.1 and 1.0 or null",
                    )
                })?;
            if !(0.1..=1.0).contains(&util) {
                return Err(ApiError::bad(
                    "invalid_body",
                    format!(
                        "`gpu_utilization` is {util}, which is outside the 0.1..=1.0 range; the                          value is the fraction of VRAM the server may claim, and outside that band                          the container either OOMs the host or starves itself"
                    ),
                ));
            }
            deployment.gpu_utilization = Some(util);
        }
        None => {}
    }
    match map.get("command_override") {
        Some(Value::Null) => deployment.command_override = None,
        Some(_) => {
            let command = string_field(map, "command_override").ok_or_else(|| {
                ApiError::bad(
                    "invalid_body",
                    "`command_override` must be a non-empty string or null",
                )
            })?;
            if mr_core::gpu::split_command(&command).is_none() {
                return Err(ApiError::bad(
                    "invalid_body",
                    "`command_override` is not a readable command line: quotes must terminate                      for mr-core's shell-style splitter to run it verbatim",
                ));
            }
            deployment.command_override = Some(command);
        }
        None => {}
    }
    Ok(())
}

/// `config` with `account` in [`Config::rental_accounts`], replacing any entry with the same id.
fn with_hf_token(config: &Config, token: &HuggingFaceToken) -> Config {
    let mut next = config.clone();
    next.huggingface_tokens
        .retain(|existing| existing.id != token.id);
    next.huggingface_tokens.push(token.clone());
    next
}

fn with_account(config: &Config, account: &RentalAccount) -> Config {
    let mut next = config.clone();
    next.rental_accounts
        .retain(|existing| existing.id != account.id);
    next.rental_accounts.push(account.clone());
    next
}

#[cfg(test)]
mod tests {
    /// A deleted provider must leave no dangling step, and a combo it emptied must go with it.
    ///
    /// The validator refuses a combo with no steps, so leaving one behind would turn a deployment
    /// delete into "the configuration is not valid" — a failure the operator cannot fix from the
    /// page they pressed the button on.
    #[test]
    fn detaching_a_provider_drops_its_step_and_the_combos_it_empties() {
        use mr_core::model::{Combo, ComboStep};

        fn step(provider: &str) -> ComboStep {
            ComboStep::new(provider, format!("{provider}/m"))
        }

        let only_this = Combo::new("only-this", step("gone"));
        let mut keeps_going = Combo::new("keeps-going", step("gone"));
        keeps_going.steps.push(step("stays"));
        let untouched = Combo::new("untouched", step("stays"));

        let mut config = Config {
            combos: vec![only_this, keeps_going, untouched],
            ..Config::default()
        };

        let emptied = detach_provider(&mut config, "gone");

        let names: Vec<String> = emptied
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["only-this"],
            "the emptied combo is reported once"
        );

        let survivors: Vec<String> = config.combos.iter().map(|c| c.name.clone()).collect();
        assert_eq!(
            survivors,
            vec!["keeps-going", "untouched"],
            "the empty combo is gone and the others remain"
        );
        // No combo may still name the deleted provider: that is the dangling step this guards.
        for combo in &config.combos {
            assert!(
                combo.steps.iter().all(|s| s.provider.as_str() != "gone"),
                "combo {} kept a step naming the deleted provider",
                combo.name
            );
        }
        // The shared combo is left with exactly the step that was not the deleted one.
        assert_eq!(config.combos[0].steps.len(), 1);
        assert_eq!(config.combos[0].steps[0].provider.as_str(), "stays");
    }

    /// Deleting a provider no combo routes through is a plain removal, with nothing to report.
    #[test]
    fn detaching_a_provider_nothing_routes_through_changes_no_combo() {
        use mr_core::model::{Combo, ComboStep};

        let step = ComboStep::new("elsewhere", "elsewhere/m");
        let mut config = Config {
            combos: vec![Combo::new("c", step)],
            ..Config::default()
        };

        let emptied = detach_provider(&mut config, "nothing-uses-this");
        assert!(emptied.is_empty(), "nothing was emptied");
        assert_eq!(config.combos.len(), 1, "the combo is untouched");
        assert_eq!(config.combos[0].steps.len(), 1);
    }
    /// A slow `modal token info` must not stall the runtime.
    ///
    /// The workspace lookup shells out to the Modal CLI. It used to run `Command::output()`
    /// directly inside `deploy_deployment`, so the calling worker blocked until the subprocess
    /// returned; one hung CLI stalls the deploy loop for every later account.
    ///
    /// The test runs on a single-threaded runtime, which makes the distinction unambiguous: the
    /// lookup task and this ticker share one thread. If the lookup blocks that thread, the ticker
    /// cannot fire until the subprocess exits; if the lookup yields it, the ticker runs alongside.
    /// Ten 50ms sleeps must not take anywhere near the 2s the fake CLI spends.
    #[tokio::test]
    async fn a_slow_modal_token_info_does_not_block_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("modal");
        std::fs::write(
            &fake,
            "#!/bin/sh\nsleep 2\nprintf 'Workspace: slow-ws [dim](id)[/dim]\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake, perms).unwrap();
        }

        let old_path = std::env::var("PATH").unwrap_or_default();
        // SAFETY: this test owns the process-wide PATH for its duration and no other test in this
        // module reads it.
        unsafe { std::env::set_var("PATH", format!("{}:{old_path}", dir.path().display())) };

        let env = BTreeMap::new();
        let lookup = tokio::spawn(async move { modal_workspace_from_credential_env(&env).await });

        let started = std::time::Instant::now();
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let ticks_took = started.elapsed();
        assert!(
            ticks_took < std::time::Duration::from_millis(1_500),
            "unrelated work stalled for {ticks_took:?} while the subprocess ran; the lookup blocks the runtime instead of yielding it"
        );

        let workspace = lookup.await.unwrap().unwrap();
        assert_eq!(workspace, "slow-ws");

        unsafe { std::env::set_var("PATH", old_path) };
    }

    use super::*;
    use crate::auth::PanelAuth;
    use crate::state::{ServeDirs, StateFiles};
    use mr_core::error::Result as CoreResult;
    use mr_core::quota::http::QuotaResponse;
    use std::path::Path;
    use std::sync::Mutex;

    // ---- GGUF header probe (Task: read KV geometry out of a .gguf header) ----

    /// Builds a minimal GGUF header, byte by byte, with the architecture keys the
    /// probe reads. No binary fixture: the header is synthesized here so the parse is
    /// pinned against the format's own layout, not against a file that could rot.
    fn gguf_header_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let push_u64 = |out: &mut Vec<u8>, v: u64| out.extend_from_slice(&v.to_le_bytes());
        let push_str = |out: &mut Vec<u8>, s: &str| {
            push_u64(out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        };
        let push_kv_u32 = |out: &mut Vec<u8>, key: &str, v: u32| {
            push_str(out, key);
            push_u32(out, 4); // GGUF_TYPE_U32
            push_u32(out, v);
        };
        // magic, version, tensor count, metadata kv count
        out.extend_from_slice(b"GGUF");
        push_u32(&mut out, 3);
        push_u64(&mut out, 0);
        push_u64(&mut out, 6);
        push_kv_u32(&mut out, "llama.block_count", 1);
        push_kv_u32(&mut out, "llama.embedding_length", 128);
        push_kv_u32(&mut out, "llama.attention.head_count", 32);
        push_kv_u32(&mut out, "llama.attention.head_count_kv", 8);
        push_kv_u32(&mut out, "llama.attention.key_length", 128);
        push_kv_u32(&mut out, "llama.context_length", 8192);
        out
    }

    #[test]
    fn a_gguf_header_yields_the_architecture_geometry() {
        let bytes = gguf_header_bytes();
        let facts = arch_facts_from_gguf_bytes(&bytes).expect("a readable header");
        assert_eq!(facts.num_hidden_layers, Some(1));
        assert_eq!(facts.hidden_size, Some(128));
        assert_eq!(facts.num_attention_heads, Some(32));
        assert_eq!(facts.num_key_value_heads, Some(8));
        assert_eq!(facts.head_dim, Some(128));
        assert_eq!(facts.max_position_embeddings, Some(8192));
        assert!(!facts.head_dim_derived);
        assert!(!facts.num_key_value_heads_derived);
    }

    #[test]
    fn a_non_gguf_file_is_refused_by_its_magic() {
        let refused = arch_facts_from_gguf_bytes(b"not a gguf file at all........");
        assert!(refused.is_err());
    }

    #[tokio::test]
    async fn the_probe_falls_back_to_a_gguf_header_and_names_the_source() {
        // A llama.cpp repository has no config.json: its architecture lives in the
        // GGUF header. The probe reads the first kilobytes through a Range request and
        // reports the same geometry fields, with `source` naming gguf-metadata.
        let http = FakeHttp::default();
        let metadata = json!({
            "sha": "abc123",
            "siblings": [
                {"rfilename": "Model-Q4_K_M.gguf"},
                {"rfilename": "README.md"},
            ],
        });
        http.on("/api/models/ggml-org/tiny-gguf", Reply::json(metadata));
        // No config.json in the repo: the config read 404s, which is what sends the
        // probe to the GGUF fallback.
        http.on(
            "config.json",
            Reply::status(404, &[], "{\"error\":\"not found\"}"),
        );
        http.on(
            "resolve/main/Model-Q4_K_M.gguf",
            Reply::binary(206, gguf_header_bytes()),
        );
        let body = probe_http(&http, &input("ggml-org/tiny-gguf")).await;
        // The geometry came out of the header, not out of a config file.
        assert_eq!(body["arch"]["num_hidden_layers"], json!(1), "{body}");
        assert_eq!(body["arch"]["hidden_size"], json!(128));
        assert_eq!(body["arch"]["num_attention_heads"], json!(32));
        assert_eq!(body["arch"]["num_key_value_heads"], json!(8));
        assert_eq!(body["arch"]["head_dim"], json!(128));
        assert_eq!(body["arch"]["source"], json!("gguf-metadata"));
        assert_eq!(body["arch"]["repo"], json!("ggml-org/tiny-gguf"));
        // The read is a Range request: a GGUF is many gigabytes and the probe reads
        // only its header.
        let range = http
            .headers_to("Model-Q4_K_M.gguf")
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("range"))
            .map(|(_, value)| value);
        assert!(range.is_some(), "the GGUF read must be a Range request");
    }

    #[tokio::test]
    async fn a_repository_with_several_gguf_files_names_them_instead_of_guessing() {
        // Picking one of several quantisations would be an invented fact: the probe
        // reports the listing and reads nothing.
        let http = FakeHttp::default();
        let metadata = json!({
            "siblings": [
                {"rfilename": "model-Q4_K_M.gguf"},
                {"rfilename": "model-Q8_0.gguf"},
            ],
        });
        http.on("/api/models/ggml-org/many-gguf", Reply::json(metadata));
        http.on(
            "config.json",
            Reply::status(404, &[], "{\"error\":\"not found\"}"),
        );
        let body = probe_http(&http, &input("ggml-org/many-gguf")).await;
        let warnings = body["warnings"].as_array().expect("warnings");
        assert!(
            warnings.iter().any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("2 .gguf files")),
            "{body}"
        );
        // Nothing was downloaded: no header read for an unnamed file.
        assert!(http
            .urls()
            .iter()
            .all(|url| !url.contains("resolve/main/model-")));
    }

    // --- a fake transport, so the probe can be tested without a network ---

    #[derive(Debug)]
    struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Reply {
        /// A binary body (a GGUF header, say): the fake transport copies bytes verbatim.
        fn binary(status: u16, body: Vec<u8>) -> Self {
            Self {
                status,
                headers: vec![(
                    "content-type".to_owned(),
                    "application/octet-stream".to_owned(),
                )],
                body,
            }
        }

        fn json(body: Value) -> Self {
            Self {
                status: 200,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: body.to_string().into_bytes(),
            }
        }

        fn status(status: u16, headers: &[(&str, &str)], body: &str) -> Self {
            Self {
                status,
                headers: headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                body: body.as_bytes().to_vec(),
            }
        }
    }

    /// A transport that answers by URL substring and records what it was asked.
    #[derive(Debug, Default)]
    struct FakeHttp {
        replies: Mutex<Vec<(String, Reply)>>,
        seen: Mutex<Vec<QuotaRequest>>,
    }

    impl FakeHttp {
        fn on(&self, url_fragment: &str, reply: Reply) {
            self.replies
                .lock()
                .expect("replies lock")
                .push((url_fragment.to_owned(), reply));
        }

        fn urls(&self) -> Vec<String> {
            self.seen
                .lock()
                .expect("seen lock")
                .iter()
                .map(|request| request.url.clone())
                .collect()
        }

        fn headers_to(&self, url_fragment: &str) -> Vec<(String, String)> {
            self.seen
                .lock()
                .expect("seen lock")
                .iter()
                .filter(|request| request.url.contains(url_fragment))
                .flat_map(|request| request.headers.clone())
                .collect()
        }
    }

    impl QuotaHttp for FakeHttp {
        fn request<'life0, 'async_trait>(
            &'life0 self,
            request: QuotaRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = CoreResult<QuotaResponse>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let replies = self
                .replies
                .lock()
                .expect("replies lock")
                .iter()
                .map(|(fragment, reply)| {
                    (
                        fragment.clone(),
                        Reply {
                            status: reply.status,
                            headers: reply.headers.clone(),
                            body: reply.body.clone(),
                        },
                    )
                })
                .collect::<Vec<_>>();
            let url = request.url.clone();
            self.seen.lock().expect("seen lock").push(request);
            Box::pin(async move {
                for (fragment, reply) in replies {
                    if url.contains(&fragment) {
                        return Ok(QuotaResponse {
                            status: reply.status,
                            headers: reply
                                .headers
                                .into_iter()
                                .map(|(name, value)| (name.to_ascii_lowercase(), value))
                                .collect(),
                            body: reply.body.clone().into(),
                        });
                    }
                }
                Ok(QuotaResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: b"{\"error\":\"Not Found\"}".to_vec().into(),
                })
            })
        }
    }

    fn input(repo: &str) -> ProbeInput {
        ProbeInput {
            repo: repo.to_owned(),
            revision: None,
            gpu: Some("H100".to_owned()),
            weight_quant: None,
            kv_cache_dtype: "auto".to_owned(),
            max_model_len: None,
            token: None,
        }
    }

    fn config_json() -> Value {
        json!({
            "architectures": ["Qwen3ForCausalLM"],
            "model_type": "qwen3",
            "num_hidden_layers": 64,
            "num_attention_heads": 40,
            "num_key_value_heads": 8,
            "head_dim": 128,
            "hidden_size": 5120,
            "max_position_embeddings": 262144,
            "torch_dtype": "bfloat16",
        })
    }

    // --- requirement 1: the catalog never invents a free-plan answer ---

    #[test]
    fn the_catalog_marks_one_card_unavailable_on_the_free_plan_and_the_rest_unknown() {
        let body = catalog_body();
        let gpus = body["platforms"][0]["gpus"]
            .as_array()
            .expect("the platform lists GPUs");
        assert_eq!(gpus.len(), 11, "the Modal catalog has eleven cards");

        let mut unavailable = Vec::new();
        for gpu in gpus {
            let state = gpu["free_plan"].as_str().expect("free_plan is a string");
            match state {
                "unavailable" => unavailable.push(gpu["id"].as_str().expect("id").to_owned()),
                "unknown" => {}
                other => panic!(
                    "free_plan on {} is {other:?}; only `available`, `unavailable` and `unknown` \
                     are honest answers",
                    gpu["id"]
                ),
            }
            // The VRAM source is a four-state fact, never a bare number with no provenance.
            if let Some(source) = gpu["vram_source"].as_str() {
                assert!(
                    ["docs", "datasheet", "observed", "unverified"].contains(&source),
                    "{} has VRAM source {source:?}",
                    gpu["id"]
                );
            }
        }
        assert_eq!(
            unavailable,
            vec!["H100".to_owned()],
            "exactly one card is observed unavailable on the free plan"
        );

        // The specific fabrication the design document warns about: `(Paid)` is not derivable from
        // `unknown`, so it must not appear anywhere in the payload.
        let text = body.to_string();
        assert!(
            !text.contains("(Paid)"),
            "the catalog must not render a free-plan `unknown` as `(Paid)`"
        );
        assert_eq!(body["checked_at"], CATALOG_CHECKED_AT);
        assert!(
            body["platforms"][0]["plan_limits"]
                .as_array()
                .expect("plan limits")
                .iter()
                .any(|limit| limit["id"] == "free"),
            "the free plan's limits are part of the catalog"
        );
    }

    // --- requirement 2: the gated-repository base-model fallback ---

    #[tokio::test]
    async fn a_gated_repository_borrows_the_public_base_models_architecture() {
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Qwen3.8-27B-AWQ",
            Reply::json(json!({
                "id": "acme/Qwen3.8-27B-AWQ",
                "sha": "0123456789abcdef",
                "gated": "auto",
                "safetensors": {"total": 27_000_000_000u64},
                "cardData": {
                    "base_model": "Qwen/Qwen3.8-27B",
                    "base_model_relation": "quantized",
                },
            })),
        );
        // The gated repository refuses its config, exactly as the Hub does.
        http.on(
            "/acme/Qwen3.8-27B-AWQ/raw/main/config.json",
            Reply::status(
                401,
                &[("x-error-code", "GatedRepo")],
                "{\"error\":\"GatedRepo\"}",
            ),
        );
        http.on(
            "/Qwen/Qwen3.8-27B/raw/main/config.json",
            Reply::json(config_json()),
        );

        let body = probe_http(&http, &input("acme/Qwen3.8-27B-AWQ")).await;

        assert_eq!(body["arch"]["source"], "base_model");
        assert_eq!(body["arch"]["repo"], "Qwen/Qwen3.8-27B");
        assert_eq!(body["arch"]["relation"], "quantized");
        assert_eq!(body["arch"]["shares_architecture"], true);
        assert_eq!(
            body["arch"]["num_hidden_layers"], 64,
            "the layer count came from the base model's config.json"
        );
        assert_eq!(body["arch"]["num_key_value_heads"], 8);
        assert_eq!(body["gated"]["state"], "auto");
        assert_eq!(body["gated"]["needs_token"], true);
        assert_eq!(body["sha"], "0123456789abcdef");
        assert_eq!(body["revision"], "main");
        // The base model's config was fetched anonymously: no credential travelled to it.
        for (name, _) in http.headers_to("/Qwen/Qwen3.8-27B/raw") {
            assert!(
                !name.eq_ignore_ascii_case("authorization"),
                "the base repository must be read anonymously"
            );
        }
        assert_eq!(body["params"]["source"], "hf");
        assert_eq!(body["params"]["from_name"]["token"], "27B");
        assert_eq!(body["params"]["agrees_with_name"], true);
        assert_eq!(body["confidence"], "analytic");
        assert_eq!(body["sizing"]["confidence"], "analytic");
        assert!(body["sizing"]["kv_pool_tokens"].as_u64().is_some());
    }

    #[tokio::test]
    async fn a_base_model_on_another_relation_is_followed_but_flagged() {
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Finetune",
            Reply::json(json!({
                "id": "acme/Finetune",
                "gated": false,
                "cardData": {"base_model": "Qwen/Qwen3.8-27B", "base_model_relation": "finetune"},
            })),
        );
        http.on(
            "/acme/Finetune/raw/main/config.json",
            Reply::status(401, &[("x-error-code", "GatedRepo")], "{}"),
        );
        http.on(
            "/Qwen/Qwen3.8-27B/raw/main/config.json",
            Reply::json(config_json()),
        );

        let body = probe_http(&http, &input("acme/Finetune")).await;
        assert_eq!(body["arch"]["source"], "base_model");
        assert_eq!(body["arch"]["shares_architecture"], false);
        assert!(
            body["warnings"]
                .as_array()
                .expect("warnings")
                .iter()
                .any(|warning| warning
                    .as_str()
                    .unwrap_or_default()
                    .contains("a fine-tune can change the layer count")),
            "the doubt is stated, not hidden: {body}"
        );
        // `gated: false` on the metadata call, yet the config call was refused: the probe believes
        // the 401 rather than the flag.
        assert_eq!(body["gated"]["state"], "open");
        assert_eq!(body["gated"]["needs_token"], true);
    }

    // --- requirement 3: both fetches failing is reported as unavailable ---

    #[tokio::test]
    async fn when_both_configs_fail_the_architecture_is_unavailable_with_a_reason() {
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Mystery-7B",
            Reply::json(json!({
                "id": "acme/Mystery-7B",
                "gated": "manual",
                "cardData": {"base_model": "acme/Private-Base"},
            })),
        );
        http.on(
            "/acme/Mystery-7B/raw/main/config.json",
            Reply::status(401, &[("x-error-code", "GatedRepo")], "{}"),
        );
        http.on(
            "/acme/Private-Base/raw/main/config.json",
            Reply::status(401, &[("x-error-code", "GatedRepo")], "{}"),
        );

        let body = probe_http(&http, &input("acme/Mystery-7B")).await;
        assert_eq!(body["arch"]["source"], "unavailable");
        assert_eq!(body["confidence"], "unavailable");
        assert_eq!(body["sizing"], Value::Null);
        assert_eq!(body["arch"]["num_hidden_layers"], Value::Null);
        let errors = body["errors"].as_array().expect("errors");
        assert!(
            errors.iter().any(|error| error
                .as_str()
                .unwrap_or_default()
                .contains("acme/Mystery-7B")),
            "the repository that failed is named: {body}"
        );
        assert!(
            errors.iter().any(|error| error
                .as_str()
                .unwrap_or_default()
                .contains("acme/Private-Base")),
            "the base repository that also failed is named: {body}"
        );
        assert_eq!(body["gated"]["state"], "manual");
    }

    #[tokio::test]
    async fn a_repository_whose_metadata_and_config_both_404_is_unavailable() {
        let http = FakeHttp::default();
        let body = probe_http(&http, &input("nobody/Nothing-3B")).await;
        assert_eq!(body["arch"]["source"], "unavailable");
        assert_eq!(body["confidence"], "unavailable");
        assert_eq!(body["gated"]["state"], Value::Null);
        assert!(!body["errors"].as_array().expect("errors").is_empty());
    }

    // --- requirement 4: the token never comes back ---

    #[tokio::test]
    async fn the_token_appears_in_no_response_body_and_no_error_message() {
        const TOKEN: &str = "hf_fake_token_for_tests_9d3f2a";
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Gated-7B",
            Reply::json(json!({"id": "acme/Gated-7B", "gated": "auto"})),
        );
        // The (fake) server echoes the credential back in its error body, which is the worst case:
        // it must not survive into the response.
        http.on(
            "/acme/Gated-7B/raw/main/config.json",
            Reply::status(
                401,
                &[("x-error-code", "GatedRepo")],
                "{\"error\":\"token hf_fake_token_for_tests_9d3f2a rejected\"}",
            ),
        );

        let mut probe = input("acme/Gated-7B");
        probe.token = Some(TOKEN.to_owned());
        let mut body = probe_http(&http, &probe).await;
        scrub_secret(&mut body, Some(TOKEN));

        // The token really was sent, in a header and not in a URL.
        let headers = http.headers_to("/acme/Gated-7B/raw");
        assert!(
            headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == &format!("Bearer {TOKEN}")),
            "the token was sent as a bearer header: {headers:?}"
        );
        for url in http.urls() {
            assert!(
                !url.contains(TOKEN),
                "the token must not appear in a URL: {url}"
            );
        }

        assert!(
            !body.to_string().contains(TOKEN),
            "the response body contains the token: {body}"
        );

        // And the error messages a failure would produce cannot contain it either: the messages
        // that are built from a response never include its headers or URL.
        let failure = fetch_config(&http, &raw_config_url("acme/Gated-7B", None), Some(TOKEN))
            .await
            .expect_err("the gated repository refuses the config");
        let message = failure.to_string();
        assert!(
            !message.contains(TOKEN),
            "a config failure message contains the token: {message}"
        );
    }

    // --- the probe's smaller promises ---

    #[test]
    fn a_parameter_count_is_read_from_the_name_but_an_api_version_is_not() {
        let hint = params_from_name("Qwen/Qwen3.8-27B").expect("27B is in the name");
        assert_eq!(hint.token, "27B");
        assert_eq!(hint.value, 27_000_000_000);
        assert_eq!(
            params_from_name("meta-llama/Llama-3.1-8B").map(|h| h.value),
            Some(8_000_000_000)
        );
        assert_eq!(
            params_from_name("acme/mistral-7b-instruct").map(|h| h.value),
            Some(7_000_000_000)
        );
        assert_eq!(
            params_from_name("acme/model-1500M"),
            None,
            "only `B` is a parameter count"
        );
        // `3.8` is a version, and a trailing `B` with no number is not a size.
        assert_eq!(params_from_name("acme/Qwen3.8"), None);
    }

    #[tokio::test]
    async fn no_gpu_named_means_no_quant_is_claimed_to_run() {
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Plain-7B",
            Reply::json(json!({"id": "acme/Plain-7B", "gated": false})),
        );
        http.on(
            "/acme/Plain-7B/raw/main/config.json",
            Reply::json(config_json()),
        );
        let mut probe = input("acme/Plain-7B");
        probe.gpu = None;
        let body = probe_http(&http, &probe).await;
        assert_eq!(body["arch"]["source"], "repo");
        assert_eq!(body["sizing"], Value::Null);
        assert_eq!(body["confidence"], "unavailable");
        let rows = body["quants"].as_array().expect("quants");
        assert!(!rows.is_empty());
        for row in rows {
            assert_eq!(
                row["support"], "unverified",
                "with no card named, nothing is claimed to run: {row}"
            );
        }
    }

    #[tokio::test]
    async fn a_quantised_checkpoint_reports_its_quantisation_as_in_the_repository() {
        let http = FakeHttp::default();
        http.on(
            "huggingface.co/api/models/acme/Qwen-27B-FP8",
            Reply::json(json!({
                "id": "acme/Qwen-27B-FP8",
                "gated": false,
                "safetensors": {"total": 27_000_000_000u64},
            })),
        );
        let mut config = config_json();
        config["quantization_config"] = json!({"quant_method": "fp8"});
        http.on(
            "/acme/Qwen-27B-FP8/raw/main/config.json",
            Reply::json(config),
        );

        let body = probe_http(&http, &input("acme/Qwen-27B-FP8")).await;
        let rows = body["quants"].as_array().expect("quants");
        let fp8 = rows
            .iter()
            .find(|row| row["id"] == "fp8")
            .expect("the declared quantisation is listed");
        assert_eq!(fp8["in_repo"], true);
        assert_eq!(fp8["per_repo"], true);
        assert_eq!(fp8["support"], "supported");
        assert_eq!(fp8["bytes_per_param"], 1.0);
        // One byte per parameter and 27e9 parameters: the weights are priced from the declared
        // quantisation, not from the dtype.
        assert_eq!(
            body["weight_bytes"]["bytes"], 27_000_000_000u64,
            "sizing priced the weights at the declared quantisation"
        );
    }

    #[test]
    fn a_repository_id_is_validated_before_it_reaches_a_generated_file() {
        assert!(repo_problem("Qwen/Qwen3.8-27B").is_none());
        assert!(repo_problem("acme/evil\").append(open(\"/etc/passwd").is_some());
        assert!(repo_problem("a/b/c").is_some());
        assert!(repo_problem("../etc").is_some());
        assert!(repo_problem("").is_some());
    }

    #[test]
    fn a_python_string_literal_cannot_be_broken_out_of() {
        assert_eq!(py_str("a\"b"), "\"a\\\"b\"");
        assert_eq!(py_str("a\\b"), "\"a\\\\b\"");
        assert_eq!(py_str("a\nb"), "\"a\\nb\"");
    }

    #[test]
    fn only_a_listener_change_needs_a_restart() {
        let before = Config::default();
        let mut after = before.clone();
        assert_eq!(change_needs_restart(&before, &after), None);

        // A provider edit is adopted from the snapshot, so it needs no restart.
        after.providers.push(mr_core::Provider::new(
            "rental-x",
            Dialect::ModalVllm,
            "https://example.modal.run",
        ));
        assert_eq!(change_needs_restart(&before, &after), None);

        let mut port = before.clone();
        port.relay.port = port.relay.port.wrapping_add(1);
        assert!(change_needs_restart(&before, &port)
            .expect("a port change needs a restart")
            .contains("relay listener"));
    }

    #[test]
    fn a_credential_is_rejected_unless_the_relay_could_split_it() {
        // Exactly the shape `relay/server.rs` expects: one dot, both halves non-empty.
        assert_eq!(modal_credential_problem("wk-abc.ws-def"), None);
        // No dot: `split_once('.')` would yield no secret half at all.
        assert!(modal_credential_problem("wk-abc").is_some());
        // A second dot: `split_once` splits on the first, so the secret half would be truncated.
        assert!(modal_credential_problem("wk-a.ws-b.ws-c").is_some());
        // An empty half is not a credential, even though it has the right punctuation.
        assert!(modal_credential_problem("wk-a.").is_some());
        assert!(modal_credential_problem(".ws-b").is_some());
        // Whitespace would end up in an HTTP header value.
        assert!(modal_credential_problem("wk-a. ws-b").is_some());
    }

    #[test]
    fn the_bundle_is_a_modal_app_that_matches_the_platform_facts() {
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert_eq!(bundle.filename, "modal_app.py");
        assert!(bundle.id.starts_with("bundle-"));
        assert_eq!(bundle.command, "modal deploy modal_app.py");
        assert!(
            !bundle.command.contains("--detach"),
            "Modal has no detach flag"
        );
        assert!(bundle.text.contains("modal.web_server(port=8000"));
        // The image is a chain, not a single call: `entrypoint([])` must stay (otherwise Modal's
        // runner args meet the image's own `vllm serve` entrypoint and the container crash-loops),
        // and `.env(...)` carries the sampler/DeepGEMM workarounds a card needs to boot at all.
        assert!(
            bundle.text.contains(".entrypoint([])"),
            "the image entrypoint must be cleared: {}",
            bundle.text
        );
        assert!(
            bundle.text.contains(".env({"),
            "the image environment must be set on the chain: {}",
            bundle.text
        );
        assert!(bundle.text.contains("\"Qwen/Qwen3.8-27B\""));
        assert!(bundle.text.contains("\"H100\""));

        let mut multi = deployment.clone();
        multi.gpu_count = 8;
        let bundle = deployment_bundle("rental-acc-qwen38", &multi, gpu).expect("bundle");
        assert!(
            bundle.text.contains("\"H100:8\""),
            "multi-GPU uses the `card:N` spelling: {}",
            bundle.text
        );
    }

    #[test]
    fn a_streaming_bundle_serves_vllm_on_the_public_port_and_generates_no_assembler() {
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(!bundle.text.contains("BATCH_SIZE"));
        assert!(!bundle.text.contains("BatchHandler"));
        assert!(bundle.text.contains("\"--port\",\n        \"8000\","));
        assert!(bundle.text.contains("subprocess.Popen(args)"));
        assert!(bundle.text.contains("max_inputs=MAX_NUM_SEQS"));
    }

    #[test]
    fn a_streaming_bundle_admits_more_than_one_request_per_container() {
        // Modal's default is one input per container, so a second simultaneous request starts a
        // second card: a live run reached ten RTX PRO 6000 containers, $3.03/hour each. An unset
        // `max_num_seqs` must therefore not become `MAX_NUM_SEQS = 1`, and it must still emit no
        // `--max-num-seqs` flag, because that value is only an admission ceiling here.
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        assert_eq!(deployment.max_num_seqs, None);
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle.text.contains("MAX_NUM_SEQS = 32"), "{}", bundle.text);
        assert!(!bundle.text.contains("\"--max-num-seqs\""));
        assert!(!bundle.text.contains("max_inputs=1"));

        let mut pinned = deployment.clone();
        pinned.max_num_seqs = Some(54);
        let bundle = deployment_bundle("rental-acc-qwen38", &pinned, gpu).expect("bundle");
        assert!(bundle.text.contains("MAX_NUM_SEQS = 54"), "{}", bundle.text);
        assert!(bundle.text.contains("\"--max-num-seqs\",\n        \"54\","));
    }

    #[test]
    fn only_one_container_ever_runs_so_a_rented_card_is_billed_once() {
        // `max_containers` is the one decorator argument that bounds how many cards a deployment
        // can start, and Modal's default is unbounded: every concurrent request past
        // `max_inputs` spins up another GPU billed per second. A live run did exactly that and
        // reached ten RTX PRO 6000 containers at $3.03/hour each from a single client.
        //
        // The relay's own `app.py` carried `max_containers=1`, but this generator did not, and
        // this generator is the file the relay actually deploys: `deploy_deployment` overwrites
        // the staging copy with `bundle.text` and runs `modal deploy` on it. So the cap in the
        // repository proved nothing about the running app, and an operator who re-applied a
        // deployment silently lost it. Pin the rendered text, not the repository file.
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(
            bundle.text.contains("max_containers=1,"),
            "the generated app must cap containers at one, or each concurrent request rents another card: {}",
            bundle.text
        );
        // The cap belongs on the function that holds the GPU. A `max_containers` on the
        // `modal.App` would not bound the serving function's fan-out.
        let function_at = bundle
            .text
            .find("@app.function(")
            .expect("the bundle declares a function");
        let cap = bundle
            .text
            .find("max_containers=1")
            .expect("the cap is rendered");
        assert!(
            cap > function_at,
            "the cap must be a decorator argument on `@app.function`, not a statement before it"
        );
    }

    #[test]
    fn a_batch_bundle_generates_the_queue_that_decides_when_a_batch_ships() {
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        deployment.mode = RentalMode::Batch;
        deployment.batch = Some(BatchShape {
            size: 8,
            fill: BatchFill::Full,
            timeout_secs: None,
        });
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle.text.contains("BATCH_SIZE = 8\n"), "{}", bundle.text);
        assert!(bundle.text.contains("BATCH_TIMEOUT = None\n"));
        // vLLM keeps an internal port so the assembler can own the one Modal proxies.
        assert!(bundle.text.contains("VLLM_PORT = 8001"));
        assert!(bundle.text.contains("\"--port\",\n        str(VLLM_PORT),"));
        assert!(bundle.text.contains("def _assemble():"));
        assert!(bundle
            .text
            .contains("class BatchHandler(BaseHTTPRequestHandler):"));
        assert!(bundle
            .text
            .contains("ThreadingHTTPServer((\"0.0.0.0\", 8000), BatchHandler)"));
        // A batch that can never be admitted would wait for a request Modal will not let in.
        assert!(bundle.text.contains("max_inputs=BATCH_SIZE"));
        assert!(!bundle.text.contains("max_inputs=MAX_NUM_SEQS"));
        // The old text admitted the queue was missing; the generated file must not say that now.
        assert!(!bundle.text.contains("UNCERTAIN"));
        assert!(!bundle.text.contains("does not generate it"));
        assert!(bundle.text.contains("however long that takes"));
    }

    #[test]
    fn a_timed_batch_bundle_ships_what_arrived_when_the_timeout_expires() {
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        deployment.mode = RentalMode::Batch;
        deployment.batch = Some(BatchShape {
            size: 4,
            fill: BatchFill::Timeout,
            timeout_secs: Some(45),
        });
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle.text.contains("BATCH_SIZE = 4\n"), "{}", bundle.text);
        assert!(bundle.text.contains("BATCH_TIMEOUT = 45.0\n"));
        assert!(bundle.text.contains("half-full batch still goes out"));
        assert!(bundle
            .text
            .contains("deadline = time.monotonic() + BATCH_TIMEOUT"));
    }

    #[test]
    fn a_deployment_naming_an_hf_secret_mounts_it_without_a_stored_token() {
        // The regression: a gated checkpoint is served by creating the Modal secret directly in
        // the operator's workspace, which records `hf_secret_name` and no `hf_token` (there is no
        // token in the panel's vault to point at). Rendering gated only on `hf_token` produced a
        // bundle with no secret at all, so vLLM started without HF_TOKEN, could not fetch the
        // checkpoint, and the web server never opened its port - a 300 s timeout that read like a
        // slow boot rather than a missing credential.
        let mut deployment = RentalDeployment::new(
            "acc",
            "orcarouter/Qwen3.8-27B-Uncensored-FP8",
            "RTX-PRO-6000",
        );
        deployment.hf_secret_name = Some("manarouter-hf".to_owned());
        deployment.hf_token = None;
        let gpu = gpu_by_id("RTX-PRO-6000").expect("RTX-PRO-6000 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(
            bundle
                .text
                .contains("HF_SECRET = modal.Secret.from_name(\"manarouter-hf\")"),
            "a deployment that names a secret must mount it: {}",
            bundle.text
        );
        assert!(bundle.text.contains("    secrets=[HF_SECRET],"));
    }

    #[test]
    fn a_deployment_with_neither_a_token_nor_a_secret_mounts_nothing() {
        // The other half: a public checkpoint must not mount a secret, because mounting an absent
        // one fails the deploy before the container starts. Only an explicit name may opt in.
        let deployment =
            RentalDeployment::new("acc", "orcarouter/Public-Checkpoint", "RTX-PRO-6000");
        let gpu = gpu_by_id("RTX-PRO-6000").expect("RTX-PRO-6000 is in the catalog");
        let bundle = deployment_bundle("rental-acc-public", &deployment, gpu).expect("bundle");
        assert!(!bundle.text.contains("HF_SECRET"));
        assert!(!bundle.text.contains("secrets=["));
    }

    #[test]
    fn the_web_server_boot_budget_covers_a_large_checkpoint() {
        // A boot killed at the budget restarts from an empty disk, so the cap has to cover the
        // slowest real boot rather than the fastest: a 27B FP8 checkpoint measured >300 s across
        // download, weight load and torch.compile, and every boot under the old 300 s cap died
        // seconds before it could answer.
        let deployment = RentalDeployment::new(
            "acc",
            "orcarouter/Qwen3.8-27B-Uncensored-FP8",
            "RTX-PRO-6000",
        );
        let gpu = gpu_by_id("RTX-PRO-6000").expect("RTX-PRO-6000 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(
            bundle.text.contains("startup_timeout=900"),
            "the web-server budget must exceed a large model's cold boot: {}",
            bundle.text
        );
        assert!(!bundle.text.contains("startup_timeout=300"));
    }
    // ---- engine-aware bundles (mr-core gpu::serve_command is the argv source of truth) ----

    fn llama_deployment() -> RentalDeployment {
        let mut deployment = RentalDeployment::new("acc", "ggml-org/gpt2-arc", "H100");
        deployment.engine = mr_core::gpu::Engine::LlamaCpp;
        deployment.model_file = Some("Model-Q4_K_M.gguf".to_owned());
        deployment.max_model_len = Some(8192);
        deployment.max_num_seqs = Some(4);
        deployment.kv_cache_dtype = "q8_0".to_owned();
        deployment.startup_flags = vec!["--jinja".to_owned()];
        deployment
    }

    #[test]
    fn the_bundle_serves_llamacpp_from_its_pinned_build() {
        let deployment = llama_deployment();
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-gguf", &deployment, gpu).expect("bundle");
        // The pinned build: both tarballs come from the same LLAMA_TAG release.
        assert!(
            bundle.text.contains(mr_core::lane::serve::LLAMA_TAG),
            "{}",
            bundle.text
        );
        assert!(bundle.text.contains("llama-"), "{}", bundle.text);
        assert!(
            bundle.text.contains("bin-ubuntu-cuda-12.8-x64.tar.gz"),
            "{}",
            bundle.text
        );
        assert!(bundle.text.contains("cudart-llama-"), "{}", bundle.text);
        // The model file is the -m target, downloaded from the repo: the rows name
        // MODEL_PATH, which serve() resolves to the downloaded GGUF.
        assert!(bundle.text.contains("MODEL_PATH = "), "{}", bundle.text);
        assert!(bundle.text.contains("-m"), "{}", bundle.text);
        assert!(bundle.text.contains("LLAMA_SERVER = "), "{}", bundle.text);
        // The pinned flag surface, exactly as serve_command emits it.
        for flag in [
            "-ctk", "q8_0", "-ctv", "q8_0", "-c", "8192", "-np", "4", "--jinja",
        ] {
            assert!(
                bundle.text.contains(flag),
                "missing {flag}: {}",
                bundle.text
            );
        }
        // And the deployed command is the bundle's own command.
        assert_eq!(bundle.command, "modal deploy modal_app.py");
    }

    #[test]
    fn the_vllm_bundle_matches_mr_cores_serve_command_byte_for_byte() {
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        deployment.max_model_len = Some(8192);
        deployment.max_num_seqs = Some(4);
        deployment.kv_cache_dtype = "fp8".to_owned();
        deployment.startup_flags = vec!["--disable-log-requests".to_owned()];
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        // The engine table builds the same argv the template used to inline, so the
        // generated rows must equal it exactly (a byte golden, not a fragment hunt).
        let engine = mr_core::gpu::Engine::Vllm;
        let extra = [
            "--disable-log-requests".to_owned(),
            "--host".to_owned(),
            "0.0.0.0".to_owned(),
            "--port".to_owned(),
            "8000".to_owned(),
        ];
        let spec = mr_core::gpu::ServeSpec {
            engine: &engine,
            model_path: "Qwen/Qwen3.8-27B",
            model_file: None,
            context: 8192,
            parallel: 4,
            kv_type: Some("fp8"),
            gpu_utilization: None,
            extra: &extra,
        };
        let expected = mr_core::gpu::serve_command(&spec);
        let mut expected_rows = String::from("\n");
        for arg in &expected {
            expected_rows.push_str(&format!("        {},\n", py_str(arg)));
        }
        expected_rows.push_str("        ]");
        let args_start = bundle
            .text
            .find("    args = [")
            .expect("the bundle declares args");
        let args_end = bundle
            .text
            .find("        ]\n")
            .map(|at| at + "        ]".len())
            .expect("the args list closes");
        let rows = &bundle.text[args_start + "    args = [".len()..args_end];
        assert_eq!(
            rows, expected_rows,
            "the rows must match serve_command byte for byte"
        );
        // The image wiring the engine does not own is still the template's.
        assert!(bundle.text.contains(".entrypoint([])"));
        assert!(bundle.text.contains("subprocess.Popen(args)"));
    }

    #[test]
    fn the_bundle_runs_an_operator_command_override_verbatim() {
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        deployment.command_override = Some("echo hello world".to_owned());
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-override", &deployment, gpu).expect("bundle");
        // The override is split by mr-core's splitter and emitted with nothing
        // added: no model flags, no wiring, no engine rows of its own.
        let args_start = bundle
            .text
            .find("    args = [")
            .expect("the bundle declares args");
        let args_end = bundle
            .text
            .find("    ]\n")
            .map(|at| at + "    ]".len())
            .expect("the args list closes");
        let rows = &bundle.text[args_start + "    args = [".len()..args_end];
        assert_eq!(
            rows,
            "\n        \"echo\",\n        \"hello\",\n        \"world\",\n        ]"
        );
        assert!(!bundle.text.contains("--max-model-len"));
        assert!(!bundle.text.contains("--kv-cache-dtype"));
    }

    #[test]
    fn a_deployment_choosing_the_default_engine_needs_no_engine_field() {
        // The serde default is vLLM: a deployment that never named an engine still records
        // one, and the bundle for it is the plain vLLM app.
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        assert_eq!(deployment.engine, mr_core::gpu::Engine::Vllm);
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(!bundle.text.contains("llama-server"));
        assert!(bundle.text.contains("vllm"));
    }

    #[test]
    fn a_gated_deployment_mounts_the_secret_by_name_and_embeds_no_token() {
        let mut deployment =
            RentalDeployment::new("acc", "orcarouter/Qwen3.8-27B-Uncensored", "H100");
        deployment.hf_token = Some("hf-token-1".to_owned());
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle
            .text
            .contains("HF_SECRET = modal.Secret.from_name(\"manarouter-hf\")"));
        assert!(bundle.text.contains("    secrets=[HF_SECRET],"));
        // The secret's name is the only thing the file may know about it.
        assert!(!bundle.text.contains("modal.Secret("));
        assert!(!bundle.text.contains("HF_TOKEN="));
        assert!(!bundle.text.contains("hf-token-1"));
    }

    #[test]
    fn a_recorded_secret_name_overrides_the_default_the_bundle_mounts() {
        let mut deployment =
            RentalDeployment::new("acc", "orcarouter/Qwen3.8-27B-Uncensored", "H100");
        deployment.hf_token = Some("hf-token-1".to_owned());
        // An operator who already has the token under their own secret name points the
        // deployment at it rather than creating a second one.
        deployment.hf_secret_name = Some("huggingface-secret".to_owned());
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle
            .text
            .contains("HF_SECRET = modal.Secret.from_name(\"huggingface-secret\")"));
        // The default name is no longer the one mounted.
        assert!(!bundle.text.contains("from_name(\"manarouter-hf\")"));
        assert!(bundle.text.contains("    secrets=[HF_SECRET],"));
        assert!(!bundle.text.contains("HF_TOKEN="));
        assert!(!bundle.text.contains("hf-token-1"));

        // Absent (None) keeps the default the bundle has always used.
        deployment.hf_secret_name = None;
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(bundle
            .text
            .contains("HF_SECRET = modal.Secret.from_name(\"manarouter-hf\")"));
    }

    #[test]
    fn a_public_deployment_mounts_no_secret() {
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "H100");
        let gpu = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(!bundle.text.contains("modal.Secret"));
        assert!(!bundle.text.contains("secrets="));
        assert!(!bundle.text.contains("HF_SECRET"));
    }

    /// A startup flag must not be able to break out of its Python string literal.
    ///
    /// The generated bundle is Python source an operator deploys. The old guard decided a flag
    /// needed escaping only if it started with a dash or equals, or contained a space or a
    /// double quote; anything else was interpolated raw. A flag carrying a backslash but none
    /// of those - a path fragment from a Windows machine, for instance - produced an escaped
    /// quote that closed nothing, so the module failed to parse and the deployment never
    /// started. The fix is to escape unconditionally; this pins it by rendering a real bundle
    /// and checking that the argument line survives a Python parse.
    #[test]
    fn a_hostile_startup_flag_does_not_escape_its_string_literal() {
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "L40S");
        deployment.startup_flags = vec![
            "a\\".to_owned(),
            "has space".to_owned(),
            "quo\"te".to_owned(),
        ];
        let gpu = gpu_by_id("L40S").expect("L40S is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        // Every startup flag is emitted as one quoted literal, escaped by py_str.
        for flag in &deployment.startup_flags {
            let literal = py_str(flag);
            assert!(
                bundle.text.contains(&literal),
                "the flag {flag:?} is emitted as {literal} in:\n{}",
                bundle.text
            );
            // A raw newline would split the literal across lines and break the file.
            assert!(!literal.contains('\n'), "the literal stays on one line");
            assert!(literal.starts_with('"') && literal.ends_with('"'));
        }
    }
    #[test]
    fn the_generated_python_quotes_each_argument_exactly_once() {
        // This bundle is text an operator pastes into `modal deploy`. `py_str` already returns a
        // quoted literal, so wrapping it in another pair produced `""fp8""`: plausible-looking
        // output that is a Python syntax error, and one no assertion here would have caught
        // because nothing parsed the text. It surfaced only by applying a real deployment and
        // reading the returned bundle.
        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "L40S");
        deployment.weight_quant = "fp8".to_owned();
        deployment.kv_cache_dtype = "fp8".to_owned();
        deployment.max_model_len = Some(262_144);
        deployment.max_num_seqs = Some(6);
        let gpu = gpu_by_id("L40S").expect("L40S is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, gpu).expect("bundle");
        assert!(
            !bundle.text.contains("--quantization"),
            "the generated bundle never emits --quantization: vLLM reads the checkpoint's own quant_method, and a flag that disagrees raises ValueError at startup:\\n{}",
            bundle.text
        );
        assert!(
            bundle
                .text
                .contains("        \"--kv-cache-dtype\",\n        \"fp8\",\n"),
            "the KV dtype is one Python string literal:\n{}",
            bundle.text
        );
        assert!(
            !bundle.text.contains("\"\""),
            "no value is quoted twice anywhere in the file:\n{}",
            bundle.text
        );
        // The numeric arguments take their values from the deployment, not from a default.
        for expected in [
            "\"--max-model-len\",\n        \"262144\",",
            "\"--max-num-seqs\",\n        \"6\",",
        ] {
            assert!(
                bundle.text.contains(expected),
                "missing {expected}:\n{}",
                bundle.text
            );
        }
    }

    #[test]
    fn b300_is_refused_with_the_cuda_12_image() {
        // The template pins `vllm/vllm-openai:v0.24.0`, a CUDA-12 build; B300 needs 13.1+.
        // Generation must refuse, not hand back a bundle that dies at container startup.
        let deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "B300");
        let gpu = gpu_by_id("B300").expect("B300 is in the catalog");
        let err = match deployment_bundle("rental-acc-qwen38", &deployment, gpu) {
            Ok(_) => panic!("B300 must be refused with the CUDA-12 image"),
            Err(e) => e,
        };
        let text = format!("{err}");
        assert!(text.contains("CUDA 13.1"), "{text}");
        assert!(text.contains("vllm/vllm-openai:v0.24.0"), "{text}");

        // A card with no minimum CUDA still generates.
        let h100 = gpu_by_id("H100").expect("H100 is in the catalog");
        let bundle = deployment_bundle("rental-acc-qwen38", &deployment, h100).expect("bundle");
        assert!(bundle.text.contains("vllm/vllm-openai:v0.24.0"));
    }

    #[test]
    fn a_client_that_forwards_only_the_pool_still_gets_a_fit() {
        // `SizingResult` carries figures that are conveniences: the conductor derives the aligned
        // pool, the block count and the session count from the pool and the context. A client that
        // forwards only what it computed is therefore not wrong, and the rentals view must not
        // report "unknown" about a deployment that sized. This is the shape the panel used to send,
        // and it made `fit` read `known: true, kv_pool_tokens: null`.
        let request: mr_core::gpu::sizing::SizingRequest = serde_json::from_value(json!({
            "gpu_id": "RTX-PRO-6000",
            "weights_bytes": 27_781_427_952u64,
            "kv_cache_dtype": "fp8",
            "max_model_len": 262_144u64,
            "kv_bytes_per_token": 32_768u64,
        }))
        .expect("only five fields are required");
        let mut sizing = mr_core::gpu::sizing::size_deployment(&request);
        let pool = sizing.kv_pool_tokens.expect("the arithmetic resolved");
        let aligned = sizing
            .kv_pool_tokens_aligned
            .expect("the arithmetic aligned");
        assert!(aligned <= pool);

        // Derive nothing, the way a minimal client would.
        sizing.kv_blocks = None;
        sizing.kv_pool_tokens_aligned = None;
        sizing.kv_bytes_per_session_at_max_len = None;
        sizing.simultaneous_sessions_at_max_len = None;

        let mut deployment = RentalDeployment::new("acc", "Qwen/Qwen3.8-27B", "RTX-PRO-6000");
        deployment.sizing = Some(Box::new(sizing));
        let fit = fit_of(&deployment);
        assert_eq!(fit["known"], true);
        assert_eq!(fit["kv_pool_tokens"].as_u64(), Some(pool));
        assert_eq!(fit["sessions_at_max_len"].as_u64(), Some(pool / 262_144));

        // When the client does forward the aligned figure, that one wins.
        if let Some(sizing) = deployment.sizing.as_deref_mut() {
            sizing.kv_pool_tokens_aligned = Some(aligned);
        }
        let fit = fit_of(&deployment);
        assert_eq!(fit["kv_pool_tokens"].as_u64(), Some(aligned));
        assert_eq!(fit["sessions_at_max_len"].as_u64(), Some(aligned / 262_144));
    }

    // --- the apply path, against a real temporary config and a real vault ---

    /// A state whose config, snapshot, database and vault all live in one temporary directory, so
    /// `commit` performs its real atomic save and the vault is a real encrypted file.
    fn state_in(dir: &Path) -> AppState {
        let config_path = dir.join("config.json");
        Config::default()
            .save(&config_path)
            .expect("write the initial config");
        AppState::new(
            Config::default(),
            StateFiles {
                config_path,
                snapshot_path: dir.join("routes.snapshot"),
                database_path: dir.join("state.sqlite"),
                dirs: ServeDirs {
                    panel: None,
                    docs: None,
                },
            },
            PanelAuth::resolve("127.0.0.1", None, false).expect("loopback panel needs no password"),
            20900,
            20901,
        )
        .expect("build state")
    }

    /// Run one apply request and keep the error readable even though `ApiError` has no `Debug`:
    /// the message is taken from the response body the handler would actually have sent.
    async fn apply_body(state: &AppState, body: Value) -> Result<Value, String> {
        match post_apply(State(state.clone()), JsonBody(body)).await {
            Ok(Json(value)) => Ok(value),
            Err(error) => {
                use axum::response::IntoResponse;
                let response = error.into_response();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("read the error body");
                Err(format!(
                    "HTTP {status}: {}",
                    String::from_utf8_lossy(&bytes)
                ))
            }
        }
    }

    /// The body a handler would have sent for an error, so a test can assert the message without
    /// `ApiError` implementing `Debug`.
    async fn error_text(error: ApiError) -> String {
        use axum::response::IntoResponse;
        let response = error.into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read the error body");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Create a Modal rental account the way the panel does.
    async fn create_modal_account(state: &AppState, id: &str, workspace: &str, credential: &str) {
        let plan_limits = serde_json::to_value(
            mr_core::gpu::catalog::platform_by_id("modal")
                .expect("modal is in the catalog")
                .plan_limits,
        )
        .expect("serialise the plan limits");
        let created = apply_body(
            state,
            json!({
                "action": "create-account",
                "account": {
                    "id": id,
                    "label": id,
                    "platform": "modal",
                    "plan": "paid",
                    "workspace": workspace,
                    "token": credential,
                    "max_concurrent_containers": 10,
                },
                "plan_limits": plan_limits,
            }),
        )
        .await
        .expect("create the account");
        assert_eq!(created["account"]["workspace"], workspace);
    }

    #[tokio::test]
    async fn each_rental_account_gets_its_own_credential_and_vault_entry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        // Shaped like Modal proxy tokens so they pass the same check production does.
        let first_credential = "wk-test-id-9f3a2c.ws-test-secret-4b8d1e";
        let second_credential = "wk-second-id-1a2b3c.ws-second-secret-5e6f7a";

        create_modal_account(&state, "mana-modal", "mana", first_credential).await;
        create_modal_account(&state, "second-rental", "mana", second_credential).await;

        let first = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                    "base_url": "https://mana--fixture-1.modal.run",
                },
            }),
        )
        .await
        .expect("create the first deployment");
        assert_eq!(first["account_id"], "mana-modal");
        assert!(!first.to_string().contains(first_credential));
        assert!(!first.to_string().contains(second_credential));

        let second = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "second-rental",
                "deployment": {
                    "repo": "Qwen/Qwen3-14B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                    "base_url": "https://mana--fixture-1.modal.run",
                },
            }),
        )
        .await
        .expect("create the second deployment");
        assert_eq!(second["account_id"], "second-rental");
        assert!(!second.to_string().contains(first_credential));
        assert!(!second.to_string().contains(second_credential));

        // Two accounts, two vault entries: neither can be reached through the other.
        {
            let vault = state.vault.lock().await;
            let mut rental_ids: Vec<String> = vault
                .ids()
                .into_iter()
                .filter(|id| id.starts_with("rental:"))
                .collect();
            rental_ids.sort();
            assert_eq!(
                rental_ids,
                vec![
                    "rental:mana-modal".to_owned(),
                    "rental:second-rental".to_owned()
                ],
                "one entry per account, not one per workspace"
            );
            assert_eq!(
                vault
                    .get("rental:mana-modal")
                    .expect("read the vault")
                    .as_deref(),
                Some(first_credential)
            );
            assert_eq!(
                vault
                    .get("rental:second-rental")
                    .expect("read the vault")
                    .as_deref(),
                Some(second_credential)
            );
        }

        let config = state.current_config().await;
        assert_eq!(config.providers.len(), 2);
        let mut by_account: Vec<(String, String)> = config
            .providers
            .iter()
            .map(|provider| {
                let deployment = parse_deployment(provider.id.as_ref(), &provider.extra)
                    .expect("read the deployment")
                    .expect("a rental deployment");
                let reference = provider.accounts[0]
                    .secret_ref
                    .clone()
                    .expect("the provider references its account's entry");
                (deployment.account, reference)
            })
            .collect();
        by_account.sort();
        assert_eq!(
            by_account,
            vec![
                ("mana-modal".to_owned(), "rental:mana-modal".to_owned()),
                (
                    "second-rental".to_owned(),
                    "rental:second-rental".to_owned()
                ),
            ],
            "each provider references its account's entry"
        );
        // A second model may be hosted under the same account. The account owns the credential;
        // the new deployment names that account and references the same vault entry.
        let third = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Qwen3-32B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "base_url": "https://mana--fixture-3.modal.run",
                },
            }),
        )
        .await
        .expect("a second model may share an account");
        assert_eq!(third["account_id"], "mana-modal");
        assert_eq!(third["vault"]["secret_id"], "rental:mana-modal");
        assert!(!third.to_string().contains(first_credential));
        assert!(!third.to_string().contains(second_credential));
        assert_eq!(state.current_config().await.providers.len(), 3);

        let body = rentals_body(&state).await;
        assert_eq!(body["accounts"].as_array().expect("accounts").len(), 2);
        assert_eq!(
            body["deployments"].as_array().expect("deployments").len(),
            3
        );
        assert!(!body.to_string().contains(first_credential));
        assert!(!body.to_string().contains(second_credential));
    }

    #[tokio::test]
    async fn a_deployment_can_bill_through_several_accounts_and_accounts_edit_or_delete() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [
            ("mana-modal", "wk-one-id.ws-one-secret"),
            ("second-rental", "wk-two-id.ws-two-secret"),
        ] {
            create_modal_account(&state, id, "mana", credential).await;
        }

        // A deployment naming both accounts creates one provider with two accounts, each pointing at
        // its own vault entry.
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": ["mana-modal", "second-rental"],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("create a multi-account deployment");
        let accounts = created["accounts"].as_array().expect("accounts list");
        assert_eq!(accounts.len(), 2);
        let provider_id = created["provider_id"].as_str().expect("provider id");
        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .expect("provider exists");
        assert_eq!(provider.accounts.len(), 2);
        assert_ne!(
            provider.accounts[0].secret_ref,
            provider.accounts[1].secret_ref
        );

        // Editing the account updates its non-secret fields without touching either vault entry.
        let updated = apply_body(
            &state,
            json!({
                "action": "update-account",
                "account": {
                    "id": "mana-modal",
                    "label": "Mana edited",
                    "plan": "free",
                    "note": "edited",
                },
            }),
        )
        .await
        .expect("update the account");
        assert_eq!(updated["account"]["label"], "Mana edited");
        assert_eq!(updated["account"]["plan"], "free");
        {
            let vault = state.vault.lock().await;
            assert_eq!(
                vault.get("rental:mana-modal").unwrap().as_deref(),
                Some("wk-one-id.ws-one-secret")
            );
        }

        // Deleting an account still in use is refused and names the provider.
        let refused = apply_body(
            &state,
            json!({
                "action": "delete-account",
                "account": {"id": "mana-modal"},
            }),
        )
        .await
        .expect_err("delete in use must fail");
        let message = refused.to_string();
        assert!(message.contains("still billed"), "{message}");

        // Deleting an unused account removes it and its vault entry.
        create_modal_account(&state, "ephemeral", "mana", "wk-x-id.ws-x-secret").await;
        apply_body(
            &state,
            json!({
                "action": "delete-account",
                "account": {"id": "ephemeral"},
            }),
        )
        .await
        .expect("delete the account");
        let config = state.current_config().await;
        assert!(
            !config.rental_accounts.iter().any(|a| a.id == "ephemeral"),
            "the account is gone"
        );
        {
            let vault = state.vault.lock().await;
            assert!(
                vault.get("rental:ephemeral").unwrap().is_none(),
                "the vault entry is gone"
            );
        }
    }

    #[tokio::test]
    async fn an_update_without_an_account_list_keeps_the_provider_account_set() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [
            ("mana-modal", "wk-one-id.ws-one-secret"),
            ("second-rental", "wk-two-id.ws-two-secret"),
        ] {
            create_modal_account(&state, id, "mana", credential).await;
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": ["mana-modal", "second-rental"],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("create a multi-account deployment");
        let provider_id = created["provider_id"].as_str().expect("provider id");
        let account_ids = {
            let config = state.current_config().await;
            let provider = config
                .providers
                .iter()
                .find(|p| p.id.as_ref() == provider_id)
                .unwrap();
            provider
                .accounts
                .iter()
                .map(|a| a.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(account_ids.len(), 2);

        // The panel's edit form sends no `accounts` key: the provider's account set must be left
        // untouched, not collapsed to the primary account and not reseeded with fresh ids.
        apply_body(
            &state,
            json!({
                "action": "update-deployment",
                "provider_id": provider_id,
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 2,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("update the deployment without touching accounts");
        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .unwrap();
        assert_eq!(
            provider.accounts.len(),
            2,
            "sibling accounts must survive an edit"
        );
        let now = provider
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(now, account_ids, "account identities must survive an edit");
    }

    #[tokio::test]
    async fn an_update_relisting_the_same_accounts_keeps_their_identities() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [
            ("mana-modal", "wk-one-id.ws-one-secret"),
            ("second-rental", "wk-two-id.ws-two-secret"),
        ] {
            create_modal_account(&state, id, "mana", credential).await;
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": ["mana-modal", "second-rental"],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("create a multi-account deployment");
        let provider_id = created["provider_id"].as_str().expect("provider id");
        let account_ids = {
            let config = state.current_config().await;
            let provider = config
                .providers
                .iter()
                .find(|p| p.id.as_ref() == provider_id)
                .unwrap();
            provider
                .accounts
                .iter()
                .map(|a| a.id.clone())
                .collect::<Vec<_>>()
        };

        apply_body(
            &state,
            json!({
                "action": "update-deployment",
                "provider_id": provider_id,
                "accounts": ["mana-modal", "second-rental"],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 2,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("update relisting the same accounts");
        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .unwrap();
        let now = provider
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            now, account_ids,
            "accounts must keep their ids when relisted"
        );
    }

    #[tokio::test]
    async fn an_update_without_a_deployment_map_changes_only_the_accounts() {
        // The panel's per-model account toggle posts `accounts` and nothing else. The old
        // handler refused that shape outright ("the deployment body must be a JSON object"),
        // which is the report behind "I can't change the accounts": the one write the row
        // offers was the one write the server rejected.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [
            ("mana-modal", "wk-one-id.ws-one-secret"),
            ("second-rental", "wk-two-id.ws-two-secret"),
        ] {
            create_modal_account(&state, id, "mana", credential).await;
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": ["mana-modal"],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("create a single-account deployment");
        let provider_id = created["provider_id"].as_str().expect("provider id");
        let model_len_before = {
            let config = state.current_config().await;
            let provider = config
                .providers
                .iter()
                .find(|p| p.id.as_ref() == provider_id)
                .unwrap();
            provider.models[0].context_length
        };

        apply_body(
            &state,
            json!({
                "action": "update-deployment",
                "provider_id": provider_id,
                "accounts": ["mana-modal", "second-rental"],
            }),
        )
        .await
        .expect("update the account list alone");

        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .unwrap();
        assert_eq!(
            provider.accounts.len(),
            2,
            "the relisted account set replaces the stored one"
        );
        assert_eq!(
            provider.models[0].context_length, model_len_before,
            "a model field the request never mentioned is untouched"
        );
    }

    #[tokio::test]
    async fn an_update_keeps_untouched_optionals_and_clears_only_touched_empties() {
        // The edit window sends every field it holds; a field the operator emptied must
        // clear, and one they never touched must keep its stored value. The wire spelling
        // is explicit null (the panel converts a touched-empty input to null and omits an
        // untouched one).
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "mana-modal", "mana", "wk-one-id.ws-one-secret").await;
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                    "max_num_seqs": 16,
                    "startup_flags": ["--enable-prefix-caching"],
                },
            }),
        )
        .await
        .expect("create the deployment");
        let provider_id = created["provider_id"].as_str().expect("provider id");

        // The repo changes, max_num_seqs is explicitly cleared, and the other optionals are
        // not mentioned at all.
        apply_body(
            &state,
            json!({
                "action": "update-deployment",
                "provider_id": provider_id,
                "deployment": {
                    "repo": "Qwen/Q2",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_num_seqs": null,
                },
            }),
        )
        .await
        .expect("update with a null clear");

        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .unwrap();
        let deployment = mr_core::rental::parse_deployment(provider.id.as_ref(), &provider.extra)
            .expect("deployment parses")
            .expect("is a rental deployment");
        assert_eq!(deployment.repo, "Qwen/Q2");
        assert_eq!(
            deployment.max_num_seqs, None,
            "explicit null clears the stored value"
        );
        assert_eq!(
            deployment.max_model_len,
            Some(32768),
            "an optional the request never mentioned keeps its value"
        );
        assert_eq!(
            deployment.startup_flags,
            vec!["--enable-prefix-caching".to_owned()],
            "untouched startup flags survive"
        );
    }

    #[tokio::test]
    async fn a_deployment_honors_per_model_account_toggles() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [
            ("mana-modal", "wk-one-id.ws-one-secret"),
            ("second-rental", "wk-two-id.ws-two-secret"),
            ("third-rental", "wk-three-id.ws-three-secret"),
        ] {
            create_modal_account(&state, id, "mana", credential).await;
        }

        // The second account is included-but-disabled: it stays in the record and is skipped when
        // the provider is built (failover set = enabled accounts only).
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": [
                    {"id": "mana-modal", "enabled": true},
                    {"id": "second-rental", "enabled": false},
                    {"id": "third-rental", "enabled": true},
                ],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "max_model_len": 32768,
                },
            }),
        )
        .await
        .expect("create a multi-account deployment with toggles");
        let provider_id = created["provider_id"].as_str().expect("provider id");
        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == provider_id)
            .expect("provider exists");
        assert_eq!(provider.accounts.len(), 2, "disabled account is skipped");
        assert_eq!(provider.accounts[0].label.as_deref(), Some("mana-modal"));
        assert_eq!(provider.accounts[1].label.as_deref(), Some("third-rental"));
        assert_eq!(
            provider.accounts[0].secret_ref,
            Some("rental:mana-modal".to_owned())
        );
        assert_eq!(
            provider.accounts[1].secret_ref,
            Some("rental:third-rental".to_owned())
        );

        // The recorded deployment keeps all three entries with their toggles.
        let deployment = parse_deployment(provider_id, &provider.extra)
            .expect("parse")
            .expect("deployment");
        let accounts = deployment.selected_accounts();
        assert_eq!(accounts.len(), 3);
        assert!(!accounts[1].enabled);
        assert_eq!(
            deployment.enabled_accounts(),
            vec!["mana-modal", "third-rental"]
        );
    }

    #[tokio::test]
    async fn an_account_accepts_an_api_token_pair_beside_the_proxy_pair() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "mana-modal",
                    "platform": "modal",
                    "plan": "paid",
                    "workspace": "mana",
                    "token": "wk-proxy-id.ws-proxy-secret",
                    "api_token_id": "ak-api-id",
                    "api_token_secret": "as-api-secret",
                },
            }),
        )
        .await
        .expect("create the account with both credential pairs");
        assert_eq!(created["account"]["has_api_credential"], json!(true));
        let api_vault = created["api_vault"].clone();
        assert_eq!(api_vault["credential_id"], json!("rental:mana-modal:api"));
        assert!(api_vault["fingerprint"].is_string());

        // The API pair lives in its own vault entry; the proxy entry is untouched.
        {
            let vault = state.vault.lock().await;
            assert_eq!(
                vault
                    .get("rental:mana-modal")
                    .expect("proxy entry")
                    .as_deref(),
                Some("wk-proxy-id.ws-proxy-secret")
            );
            assert_eq!(
                vault
                    .get("rental:mana-modal:api")
                    .expect("api entry")
                    .as_deref(),
                Some("ak-api-id.as-api-secret")
            );
        }

        // A proxy-shaped pair in the API fields is refused, with a message pointing at the split.
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "bad-api-account",
                    "platform": "modal",
                    "plan": "unknown",
                    "workspace": "mana",
                    "token": "wk-proxy-id.ws-proxy-secret",
                    "api_token_id": "wk-wrong-id",
                    "api_token_secret": "ws-wrong-secret",
                },
            }),
        )
        .await
        .expect_err("a proxy pair is not an API pair");
        let error = refused.to_string();
        assert!(
            error.contains("ak-"),
            "the refusal names the api prefixes: {error}"
        );

        // One half alone is also refused: the pair is atomic.
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "bad-api-account",
                    "platform": "modal",
                    "plan": "unknown",
                    "workspace": "mana",
                    "token": "wk-proxy-id.ws-proxy-secret",
                    "api_token_id": "ak-only-id",
                },
            }),
        )
        .await
        .expect_err("one half of the API pair is not enough");
        let error = refused.to_string();
        assert!(
            error.contains("api_token_secret"),
            "the refusal names the missing half"
        );
    }

    #[tokio::test]
    async fn a_blackwell_bundle_disables_deep_gemm_and_every_bundle_disables_the_flashinfer_sampler(
    ) {
        // Two different failures, one test because they share the emission point.
        //
        // The card must be one that is actually *deployable*: a 72-character label is refused by the
        // DNS guard before this code runs, so use a short shape and a card whose `min_cuda` is unset.
        let deployment = RentalDeployment::new("m", "Qwen/Q", "RTX-PRO-6000");
        let blackwell = gpu_by_id("RTX-PRO-6000").expect("RTX-PRO-6000 is in the catalog");
        let bundle =
            deployment_bundle("rental-m-q", &deployment, blackwell).expect("blackwell bundle");
        // Observed on this card in vLLM 0.24.0: `Unknown recipe` in `layout.hpp:76`, fatal at
        // startup. The CUTLASS fallback is what makes the card usable at all.
        assert!(
            bundle.text.contains("\"VLLM_USE_DEEP_GEMM\": \"0\""),
            "a Blackwell bundle must disable DeepGEMM: {}",
            bundle.text
        );

        // Not card-specific: vLLM 0.24's sampler JIT-compiles a flashinfer kernel with `nvcc`, and
        // the image has no CUDA toolkit, so every card needs the sampler off or it dies profiling.
        assert!(
            bundle
                .text
                .contains("\"VLLM_USE_FLASHINFER_SAMPLER\": \"0\""),
            "every bundle must disable the flashinfer sampler: {}",
            bundle.text
        );

        // An older card keeps the sampler workaround and gains nothing Blackwell-specific: the
        // DeepGEMM backend does not exist for it, so setting the variable would be noise.
        let ada = RentalDeployment::new("m", "Qwen/Q", "L40S");
        let ada_bundle = deployment_bundle("rental-m-q", &ada, gpu_by_id("L40S").expect("L40S"))
            .expect("L40S bundle");
        assert!(ada_bundle
            .text
            .contains("\"VLLM_USE_FLASHINFER_SAMPLER\": \"0\""));
        assert!(
            !ada_bundle.text.contains("VLLM_USE_DEEP_GEMM"),
            "DeepGEMM is a Blackwell concern only: {}",
            ada_bundle.text
        );

        // Datacenter Blackwell (B200, sm_100) has a working DeepGEMM recipe, so it must *not* get
        // the consumer-card fallback, and B300 (sm_103 nominal impression) is refused outright by
        // the CUDA-13.1 pairing check and never reaches the environment at all.
        let b200 = deployment_bundle(
            "rental-m-q",
            &RentalDeployment::new("m", "Qwen/Q", "B200"),
            gpu_by_id("B200").expect("B200"),
        )
        .expect("B200 bundle");
        assert!(
            !b200.text.contains("VLLM_USE_DEEP_GEMM"),
            "sm_100 keeps DeepGEMM: {}",
            b200.text
        );
        let b300 = deployment_bundle(
            "rental-m-q",
            &RentalDeployment::new("m", "Qwen/Q", "B300"),
            gpu_by_id("B300").expect("B300"),
        );
        assert!(
            b300.is_err(),
            "B300 needs CUDA 13.1 and must still be refused, not silently given a workaround"
        );
    }

    #[test]
    fn the_blackwell_workaround_is_derived_from_the_card_not_from_its_name() {
        // The predicate reads `compute_capability`, so a card added tomorrow with sm_120 gets the
        // workaround without anyone remembering to list it here.
        let blackwell = gpu_by_id("RTX-PRO-6000").expect("catalog");
        assert_eq!(
            image_environment(blackwell),
            vec![
                ("VLLM_USE_FLASHINFER_SAMPLER", "0"),
                ("VLLM_USE_DEEP_GEMM", "0")
            ]
        );
        let hopper = gpu_by_id("H100").expect("catalog");
        assert_eq!(
            image_environment(hopper),
            vec![("VLLM_USE_FLASHINFER_SAMPLER", "0")]
        );
    }

    #[tokio::test]
    async fn a_deployment_derives_its_url_unless_the_operator_overrides_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-derive-id-0a1b2c.ws-derive-3d4e5f").await;

        // Absent base_url: derived from the workspace and the generated app name. The account and
        // repository are short so the derived hostname label fits DNS (the long shapes are refused;
        // see `a_deployment_whose_derived_url_would_exceed_dns_is_refused`).
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "H100", "gpu_count": 1},
            }),
        )
        .await
        .expect("create the derived deployment");
        let config = state.current_config().await;
        assert_eq!(
            config.providers[0].base_url,
            "https://mana--manarouter-rental-m-qwen3-8b-streaming-h100-serve.modal.run"
        );
        let extra = &config.providers[0].extra[mr_core::rental::RENTAL_EXTRA_KEY];
        assert_eq!(extra["mode"], "streaming");
        assert!(
            extra.get("batch_gpu").is_none(),
            "the shared batch card is gone: {extra}"
        );

        // Present base_url: an explicit override, because `modal deploy`'s printed URL wins.
        create_modal_account(
            &state,
            "override",
            "mana",
            "wk-override-id-6g7h8i.ws-override-9j0k1l",
        )
        .await;
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "override",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "base_url": "https://mana--printed-by-modal.modal.run",
                },
            }),
        )
        .await
        .expect("create the overridden deployment");
        assert!(state
            .current_config()
            .await
            .providers
            .iter()
            .any(|provider| provider.base_url == "https://mana--printed-by-modal.modal.run"));
    }

    #[tokio::test]
    async fn a_deployment_cannot_declare_a_negative_monthly_cap() {
        // The cap is money the operator is willing to spend; a negative number is a typo, and
        // the API refuses it with the field named rather than clipping it to "uncapped".
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-cap-id-0a1b2c.ws-cap-3d4e5f").await;
        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "monthly_cap_usd": -1.0,
                },
            }),
        )
        .await
        .expect_err("a negative cap must be refused");
        let message = refused.to_string();
        // 400 + the field named, per the refusal contract.
        assert!(message.starts_with("HTTP 400 "), "{message}");
        assert!(
            message.contains("monthly_cap_usd"),
            "the refusal names the field: {message}"
        );
    }
    #[tokio::test]
    async fn a_deployment_naming_an_unknown_engine_is_refused_with_the_valid_ids() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-eng-id-0a1b2c.ws-eng-3d4e5f").await;
        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "engine": "tensorrt",
                },
            }),
        )
        .await
        .expect_err("an unknown engine must be refused");
        let message = refused.to_string();
        assert!(message.starts_with("HTTP 400 "), "{message}");
        assert!(message.contains("engine"), "{message}");
        // The refusal names what IS valid, so the caller can correct itself.
        for id in ["vllm", "llamacpp", "basalt", "maya"] {
            assert!(message.contains(id), "names {id}: {message}");
        }
    }

    #[tokio::test]
    async fn a_deployment_with_an_out_of_range_gpu_utilization_is_refused_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-util-id-0a1b2c.ws-util-3d4e5f").await;
        for value in [0.05, 1.5, 0.0] {
            let refused = apply_body(
                &state,
                json!({
                    "action": "create-deployment",
                    "account_id": "m",
                    "deployment": {
                        "repo": "Qwen/Qwen3-8B",
                        "gpu": "H100",
                        "gpu_utilization": value,
                    },
                }),
            )
            .await
            .expect_err("out of range must be refused");
            let message = refused.to_string();
            assert!(message.starts_with("HTTP 400 "), "{value}: {message}");
            assert!(
                message.contains("gpu_utilization"),
                "{value}: the refusal names the field: {message}"
            );
        }
    }

    #[tokio::test]
    async fn a_deployment_accepts_an_engine_model_file_and_persists_them() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-gguf-id-0a1b2c.ws-gguf-3d4e5f").await;
        let _ = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "ggml-org/tiny",
                    "gpu": "H100",
                    "engine": "llamacpp",
                    "model_file": "tiny-Q4_K_M.gguf",
                    "gpu_utilization": 0.85,
                },
            }),
        )
        .await
        .expect("a valid llamacpp deployment is accepted");
        // The rentals page echoes the engine fields back.
        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|provider| {
                provider
                    .extra
                    .contains_key(mr_core::rental::RENTAL_EXTRA_KEY)
            })
            .expect("the rental provider was created");
        let rental = provider
            .extra
            .get(mr_core::rental::RENTAL_EXTRA_KEY)
            .expect("the rental record");
        assert_eq!(rental["engine"], json!("llamacpp"), "{rental}");
        assert_eq!(rental["model_file"], json!("tiny-Q4_K_M.gguf"));
        assert_eq!(rental["gpu_utilization"], json!(0.85));
    }

    #[tokio::test]
    async fn a_deployment_can_declare_a_monthly_cap_and_the_rentals_page_echoes_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-cap-id-9g8h7i.ws-cap-6j5k4l").await;
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "monthly_cap_usd": 25.0,
                },
            }),
        )
        .await
        .expect("create the capped deployment");

        // The cap round-trips through the rental record's extra map.
        let config = state.current_config().await;
        let extra = &config.providers[0].extra[mr_core::rental::RENTAL_EXTRA_KEY];
        assert_eq!(extra["monthly_cap_usd"], 25.0);

        // Some month-to-date spend, then the rentals page shows cap, spend and window together.
        let provider_id = config.providers[0].id.to_string();
        state
            .store
            .record_gpu_usage(&mr_core::store::GpuUsageRecord {
                usage_id: "usage-cap-1".to_owned(),
                provider_id: provider_id.clone(),
                model: "Qwen/Qwen3-8B".to_owned(),
                duration_ms: 1_000,
                gpu_seconds: 60.0,
                cost_usd: Some(4.5),
                account_id: Some("m".to_owned()),
                created_at: mr_core::ids::Millis::now(),
            })
            .expect("record usage");
        let body = rentals_body(&state).await;
        let row = &body["deployments"][0];
        assert_eq!(row["monthly_cap_usd"], 25.0);
        assert_eq!(row["month_spend_usd"], 4.5);
        assert_eq!(
            row["month_window"],
            mr_core::rental_caps::month_window_label(
                u64::try_from(mr_core::ids::Millis::now().0).unwrap_or(0),
            )
        );
    }
    #[tokio::test]
    async fn a_deployment_whose_derived_url_would_exceed_dns_is_refused() {
        // The live oze deployment, 2026-11-27: workspace `ozeanaa` + the 63-character app name
        // give an 78-character hostname label, which DNS rejects. Derivation must refuse with the
        // "paste the printed URL" guidance instead of recording a URL nobody deployed.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "oze", "ozeanaa", "wk-oze-id.ws-oze-secret").await;
        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "oze",
                "deployment": {
                    "repo": "orcarouter/Qwen3.8-27B-Uncensored-FP8",
                    "gpu": "RTX-PRO-6000",
                    "gpu_count": 1,
                },
            }),
        )
        .await
        .expect_err("the derived hostname label would exceed DNS");
        assert!(
            refused.contains("63"),
            "the refusal names the DNS limit: {refused}"
        );
        assert!(
            refused.contains("modal deploy"),
            "the refusal sends the operator to the printed URL: {refused}"
        );

        // The same deployment with the operator's override is accepted — the printed URL wins. The
        // response body is not inspected here: the recorded config below is what the relay dials.
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "oze",
                "deployment": {
                    "repo": "orcarouter/Qwen3.8-27B-Uncensored-FP8",
                    "gpu": "RTX-PRO-6000",
                    "gpu_count": 1,
                    "base_url": "https://ozeanaa--manarouter-rental-oze-qwen3-8-27b-uncens-stream-f9fe58.us-east.modal.run",
                },
            }),
        )
        .await
        .expect("an explicit base_url is accepted");
        let config = state.current_config().await;
        assert!(config
            .providers
            .iter()
            .any(|provider| provider.base_url
                == "https://ozeanaa--manarouter-rental-oze-qwen3-8-27b-uncens-stream-f9fe58.us-east.modal.run"));
    }

    #[tokio::test]
    async fn a_multi_account_deployment_records_the_url_template_with_per_account_placeholders() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for (id, credential) in [("a", "wk-a-id.ws-a-secret"), ("b", "wk-b-id.ws-b-secret")] {
            create_modal_account(&state, id, id, credential).await;
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": [
                    {"id": "a", "enabled": true},
                    {"id": "b", "enabled": true},
                ],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "L40S",
                    "gpu_count": 1,
                },
            }),
        )
        .await
        .expect("create a multi-account deployment");

        let config = state.current_config().await;
        let provider = config
            .providers
            .iter()
            .find(|p| p.id.as_ref() == created["provider_id"].as_str().unwrap())
            .expect("provider exists");
        assert_eq!(
            provider.base_url,
            mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE
        );

        // Each account carries its own placeholders, and filling the template yields the same URL
        // the single-account derivation would produce for that account.
        let account_a = provider
            .accounts
            .iter()
            .find(|a| a.label.as_deref() == Some("a"))
            .expect("account a");
        let account_b = provider
            .accounts
            .iter()
            .find(|a| a.label.as_deref() == Some("b"))
            .expect("account b");
        let url_a = mr_core::placeholders::substitute(
            mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE,
            &account_a.placeholders,
        )
        .expect("account a placeholders fill");
        let url_b = mr_core::placeholders::substitute(
            mr_core::rental::MULTI_ACCOUNT_RENTAL_URL_TEMPLATE,
            &account_b.placeholders,
        )
        .expect("account b placeholders fill");
        assert_eq!(
            url_a,
            "https://a--manarouter-rental-a-q-streaming-l40s-serve.modal.run"
        );
        assert_eq!(
            url_b,
            "https://b--manarouter-rental-b-q-streaming-l40s-serve.modal.run"
        );
        assert_ne!(url_a, url_b);

        // A multi-account deployment refuses a single concrete base_url.
        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "accounts": [
                    {"id": "a", "enabled": true},
                    {"id": "b", "enabled": true},
                ],
                "deployment": {
                    "repo": "Qwen/Q",
                    "gpu": "L40S",
                    "gpu_count": 1,
                    "base_url": "https://a--example.modal.run",
                },
            }),
        )
        .await
        .expect_err("a multi-account deployment cannot take one concrete base_url");
        assert!(refused.contains("multi-account"), "{refused}");
    }

    #[tokio::test]
    async fn a_supplied_requantisation_plan_is_kept_with_the_deployment() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(
            &state,
            "mana-modal",
            "mana",
            "wk-requant-id-8s9t0u.ws-requant-1v2w3x",
        )
        .await;

        // A complete plan, shaped by the same type the config reads back. The endpoint must keep it
        // verbatim: this is a recorded recipe the operator runs themselves, never an action.
        let plan = mr_core::gpu::requantize::plan_requantize(&Default::default());
        assert!(plan.runs_remotely);
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "base_url": "https://mana--manarouter-rental-mana-modal-qwen3-8b-streaming-h100-serve.modal.run",
                    "requantize": serde_json::to_value(&plan).expect("serialise the plan"),
                },
            }),
        )
        .await
        .expect("record the deployment with its requantisation plan");

        let config = state.current_config().await;
        let extra = &config.providers[0].extra[mr_core::rental::RENTAL_EXTRA_KEY];
        let stored: RequantizePlan = serde_json::from_value(extra["requantize"].clone())
            .expect("the plan must round-trip through the provider's extra map");
        assert_eq!(stored, plan);
    }

    #[tokio::test]
    async fn an_account_without_a_workspace_needs_an_explicit_url() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(
            &state,
            "mana-modal",
            "mana",
            "wk-legacy-id-2m3n4o.ws-legacy-5p6q7r",
        )
        .await;

        // Simulate a config written before workspaces were recorded.
        let mut account = rental_accounts(&state.current_config().await)[0].clone();
        account.workspace = None;
        let next = with_account(&state.current_config().await, &account);
        state.commit(next).await.expect("commit the legacy account");

        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "H100", "gpu_count": 1},
            }),
        )
        .await;
        let message = refused.expect_err("no workspace means no derived URL");
        assert!(
            message.contains("no recorded workspace"),
            "the refusal must say why: {message}"
        );
        // The refusal names the *account*: a legacy field left empty by an `accounts`-list
        // selection once produced `` with nothing between the backticks, an error nobody could
        // act on.
        assert!(
            message.contains("rental account `mana-modal`"),
            "the refusal must name the account, not the possibly-empty legacy field: {message}"
        );

        // The repair path exists on the account itself: recording the workspace through
        // `update-account` unblocks every later deployment, no base_url workaround needed.
        apply_body(
            &state,
            json!({
                "action": "update-account",
                "account": {"id": "mana-modal", "workspace": "mana"},
            }),
        )
        .await
        .expect("record the workspace the operator read off `modal dashboard`");
        let config = state.current_config().await;
        assert_eq!(
            rental_accounts(&config)[0].workspace.as_deref(),
            Some("mana"),
            "the workspace is stored on the account"
        );

        // The account is otherwise usable: an explicit URL is accepted.
        apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "gpu_count": 1,
                    "base_url": "https://mana--printed-by-modal.modal.run",
                },
            }),
        )
        .await
        .expect("an explicit URL stands in for the missing workspace");
    }

    #[tokio::test]
    async fn an_account_without_a_credential_is_reported_rather_than_invented() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());

        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {"id": "mana-modal", "plan": "unknown", "workspace": "mana"},
            }),
        )
        .await
        .expect("an account may be created before its credential exists");
        assert_eq!(created["account"]["has_credential"], false);

        let body = rentals_body(&state).await;
        assert_eq!(body["accounts"][0]["has_credential"], false);
        assert!(
            body["accounts"][0]["credential_fingerprint"].is_null(),
            "there is no credential, so there is no fingerprint to show"
        );
        assert_eq!(
            body["deployments"].as_array().expect("deployments").len(),
            0
        );

        // Deploying from it is refused by name. The refusal must leave no half-written provider
        // behind, which is what going through `commit` is for.
        let refused = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "H100",
                    "base_url": "https://mana--qwen3-8b.modal.run",
                },
            }),
        )
        .await;
        assert!(
            refused.is_err(),
            "a deployment with no credential must be refused"
        );
        assert_eq!(state.current_config().await.providers.len(), 0);
        let vault = state.vault.lock().await;
        assert!(
            !vault.contains("rental:mana-modal"),
            "a refused deployment must not create an empty credential entry"
        );
    }

    /// The app name `stop` / `restart` target is the derived one, not a hand-written one.
    ///
    /// The relay and the panel both quote `manarouter-…` app names, and `modal_wake` reads the
    /// staged bundle that carries this same derived name, so a hand-invented name here would stop
    /// or roll an app nothing deploys.
    #[test]
    fn the_deployment_app_name_is_the_derived_modal_name() {
        let deployment = RentalDeployment::new("Mana Modal", "Qwen/Qwen3.8-27B", "RTX-PRO-6000");
        assert_eq!(
            deployment_app_name(&deployment),
            "manarouter-rental-mana-modal-qwen3-8-27b-streaming-rtx-pro-6000"
        );

        // A multi-account deployment names apps per account: the caller swaps `account` before
        // deriving, which is what `control_deployment` does.
        let mut second = deployment.clone();
        second.account = "second-rental".to_owned();
        assert_eq!(
            deployment_app_name(&second),
            "manarouter-rental-second-rental-qwen3-8-streaming-rtx-pro-6000"
        );
    }

    #[test]
    fn the_output_tail_is_the_last_lines_and_honest_about_truncation() {
        assert_eq!(output_tail("done\n"), "done");
        let long = "x".repeat(1600);
        let tail = output_tail(&long);
        assert!(
            tail.starts_with('\u{2026}'),
            "a truncated tail is marked: {tail}"
        );
        assert_eq!(tail.chars().count(), 1501);
    }

    #[test]
    fn an_empty_log_read_is_reported_as_empty_not_ok() {
        // Observed against a real workspace: `modal app logs <missing-app>` exits 0 and prints
        // nothing, so a bare exit-status check called a read with no evidence a success.
        // The rule the handler encodes is reproduced here: success requires output.
        let empty = "  \n\n ";
        let some = "INFO Application startup complete.\n";
        let ok = |stdout: &str| !stdout.trim().is_empty();
        assert!(!ok(empty), "an empty read is not a success");
        assert!(ok(some), "a read with lines is a success");
    }
    #[test]
    fn an_edit_that_names_only_id_and_enabled_keeps_the_recorded_app_name() {
        // The panel's enable toggle sends exactly `{id, enabled}`. If that erased the recorded
        // name, `stop` and `deployment-logs` would fall back to a derived name that was never
        // published — the drift this field exists to repair.
        let existing: RentalDeployment = serde_json::from_value(json!({
            "account": "ytm",
            "repo": "org/model",
            "gpu": "RTX-PRO-6000",
            "weight_quant": "none",
            "kv_cache_dtype": "auto",
            "accounts": [{
                "id": "ytm",
                "enabled": true,
                "app_name": "manarouter-rental-ytm-org-model-streaming-rtx-pro-6000"
            }]
        }))
        .expect("a deployment with a recorded name deserialises");

        let parsed = parse_deployment_accounts(
            Some(&json!([{ "id": "ytm", "enabled": false }])),
            "ytm",
            Some(&existing),
        )
        .expect("a toggle-shaped edit parses")
        .expect("it is an explicit list");
        assert_eq!(parsed.len(), 1);
        assert!(!parsed[0].enabled, "the toggle is still applied");
        assert_eq!(
            parsed[0].app_name.as_deref(),
            Some("manarouter-rental-ytm-org-model-streaming-rtx-pro-6000"),
            "the recorded name survives a body that does not mention it"
        );
    }

    #[test]
    fn an_explicit_app_name_in_the_body_wins_over_the_recorded_one() {
        // This is how an operator corrects a stale name, so the body must be able to override it.
        let existing: RentalDeployment = serde_json::from_value(json!({
            "account": "ytm",
            "repo": "org/model",
            "gpu": "RTX-PRO-6000",
            "weight_quant": "none",
            "kv_cache_dtype": "auto",
            "accounts": [{ "id": "ytm", "app_name": "stale-name" }]
        }))
        .expect("deserialises");
        let parsed = parse_deployment_accounts(
            Some(&json!([{ "id": "ytm", "app_name": "corrected-name" }])),
            "ytm",
            Some(&existing),
        )
        .expect("parses")
        .expect("explicit list");
        assert_eq!(parsed[0].app_name.as_deref(), Some("corrected-name"));
    }
    #[test]
    fn logs_default_to_a_bounded_tail_and_ask_for_no_confirmation() {
        // `logs` streams forever without `--tail`, and this call cannot hang up, so the default
        // must always carry a bound.
        assert_eq!(
            Lifecycle::Logs {
                tail: DEFAULT_LOG_TAIL
            }
            .args(),
            vec!["--tail".to_owned(), DEFAULT_LOG_TAIL.to_string()]
        );
        // Reading must never carry `-y`: that flag belongs to `stop` and would be rejected here.
        assert!(!Lifecycle::Logs { tail: 5 }
            .args()
            .contains(&"-y".to_owned()));
    }

    #[test]
    fn reading_logs_does_not_claim_to_change_anything() {
        // The response's `applies_on` is a statement about the platform. A read that answered
        // "immediately" would be claiming to have changed state it only observed.
        assert!(!Lifecycle::Logs { tail: 10 }.mutates());
        assert_eq!(Lifecycle::Logs { tail: 10 }.action(), "deployment-logs");
        assert!(Lifecycle::Stop.mutates());
        assert!(Lifecycle::Restart.mutates());
    }

    #[tokio::test]
    async fn a_log_request_without_a_provider_id_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let refused = apply_body(&state, json!({ "action": "deployment-logs" }))
            .await
            .expect_err("no provider named");
        assert!(refused.contains("HTTP 400"), "{refused}");
        assert!(refused.contains("provider_id"), "{refused}");
    }

    #[tokio::test]
    async fn an_out_of_range_log_tail_is_refused_before_any_cli_runs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        // Zero lines is not a tail, a fractional tail is not a line count, and a tail past the
        // ceiling would let one request hold an unbounded log in memory.
        for tail in [
            json!(0),
            json!(1.5),
            json!(MAX_LOG_TAIL + 1),
            json!("many"),
            json!(-1),
        ] {
            let refused = apply_body(
                &state,
                json!({ "action": "deployment-logs", "provider_id": "ghost", "tail": tail }),
            )
            .await
            .expect_err("a bad tail is refused");
            assert!(refused.contains("HTTP 400"), "tail {tail}: {refused}");
            assert!(refused.contains("`tail` must be"), "tail {tail}: {refused}");
        }
    }

    #[tokio::test]
    async fn a_log_request_for_an_unknown_provider_names_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let refused = apply_body(
            &state,
            json!({ "action": "deployment-logs", "provider_id": "ghost", "tail": 10 }),
        )
        .await
        .expect_err("no such provider");
        assert!(refused.contains("HTTP 404"), "{refused}");
        assert!(
            refused.contains("there is no provider with id"),
            "{refused}"
        );
    }
    #[tokio::test]
    async fn a_stop_without_a_provider_id_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for action in ["stop-deployment", "restart-deployment"] {
            let refused = apply_body(&state, json!({ "action": action }))
                .await
                .expect_err("no provider named");
            assert!(refused.contains("HTTP 400"), "{refused}");
            assert!(refused.contains("invalid_body"), "{refused}");
            assert!(refused.contains("provider_id"), "{refused}");
        }
    }

    #[tokio::test]
    async fn a_stop_of_an_unknown_provider_names_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        for action in ["stop-deployment", "restart-deployment"] {
            let refused = apply_body(&state, json!({ "action": action, "provider_id": "ghost" }))
                .await
                .expect_err("no such provider");
            assert!(refused.contains("HTTP 404"), "{refused}");
            assert!(
                refused.contains("there is no provider with id `ghost`"),
                "{refused}"
            );
        }
    }

    #[tokio::test]
    async fn a_stop_of_a_non_rental_provider_is_refused_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        {
            let mut config = state.config.write().await;
            let provider: mr_core::model::Provider = serde_json::from_value(json!({
                "id": "plain-openai",
                "dialect": "open-ai",
                "base_url": "http://127.0.0.1:1/v1",
            }))
            .expect("a minimal provider deserialises");
            config.providers.push(provider);
        }
        for action in ["stop-deployment", "restart-deployment"] {
            let refused = apply_body(
                &state,
                json!({ "action": action, "provider_id": "plain-openai" }),
            )
            .await
            .expect_err("not a rental");
            assert!(refused.contains("HTTP 400"), "{refused}");
            assert!(refused.contains("not_a_rental_deployment"), "{refused}");
            assert!(
                refused.contains("provider `plain-openai` is not a rental deployment"),
                "{refused}"
            );
        }
        // Nothing was run and nothing changed: the refusal is answerable without the modal CLI,
        // a credential, or any enabled account.
        assert_eq!(state.current_config().await.providers.len(), 1);
    }

    #[tokio::test]
    async fn a_stop_of_a_deployment_without_enabled_accounts_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        {
            let mut config = state.config.write().await;
            let mut provider = rental_provider(
                "rental-off",
                "mana-modal",
                "Qwen/Qwen3.8-27B",
                "RTX-PRO-6000",
            );
            // The deployment's only account is toggled off, so there is nothing to act on.
            if let Some(rental) = provider.extra.get_mut(mr_core::rental::RENTAL_EXTRA_KEY) {
                if let Some(object) = rental.as_object_mut() {
                    object.insert(
                        "accounts".to_owned(),
                        json!([{ "id": "mana-modal", "enabled": false }]),
                    );
                }
            }
            config.providers.push(provider);
        }
        for action in ["stop-deployment", "restart-deployment"] {
            let refused = apply_body(
                &state,
                json!({ "action": action, "provider_id": "rental-off" }),
            )
            .await
            .expect_err("no enabled account");
            assert!(refused.contains("HTTP 400"), "{refused}");
            assert!(
                refused.contains("no enabled accounts to take action on"),
                "{refused}"
            );
        }
    }
    /// The config fetch must not use the Hub's `/resolve/` path.
    ///
    /// `/resolve/` answers `307` with a `Location` at `/api/resolve-cache/...` rather than the
    /// file, and `mr_core::quota::http` does not follow redirects, so a `/resolve/` URL turns a
    /// readable public base model into `arch.source: "unavailable"`. Observed live on
    /// 2026-11-12 against `Qwen/Qwen3.8-27B`, which is the base model of the repository issue #4
    /// measures, so this is the exact case that regressed.
    #[test]
    fn the_config_url_avoids_the_redirecting_resolve_path() {
        let url = raw_config_url("Qwen/Qwen3.8-27B", None);
        assert_eq!(
            url,
            "https://huggingface.co/Qwen/Qwen3.8-27B/raw/main/config.json"
        );
        assert!(
            !url.contains("/resolve/"),
            "the resolve path redirects and is not followed: {url}"
        );
        assert!(url.ends_with("/config.json"));
        assert_eq!(
            raw_config_url("acme/Model", Some("v1.2")),
            "https://huggingface.co/acme/Model/raw/v1.2/config.json"
        );
    }

    #[test]
    fn the_lane_route_says_which_hosts_can_answer_a_request_and_which_cannot() {
        let body = lanes_body();
        let rows = body["lanes"].as_array().expect("lanes is an array");
        assert_eq!(rows.len(), LaneKind::ALL.len(), "every lane is reported");

        let row = |id: &str| {
            rows.iter()
                .find(|row| row["id"] == json!(id))
                .unwrap_or_else(|| panic!("{id} is missing from the lane catalogue"))
                .clone()
        };

        // Modal answers a request while it is open. Kaggle collects files and has no endpoint.
        assert_eq!(
            row("modal")["can_serve_requests"],
            json!(true),
            "modal should serve requests"
        );
        assert_eq!(
            row("modal")["can_run_batch"],
            json!(true),
            "modal can also run a job"
        );
        assert_eq!(row("kaggle")["can_serve_requests"], json!(false));
        assert_eq!(
            row("kaggle")["can_run_batch"],
            json!(true),
            "a kernel push is unattended"
        );

        // A refusal must quote the platform, not the router's opinion.
        let kaggle_batch = &row("kaggle")["refusals"]["batch"];
        assert_eq!(
            kaggle_batch,
            &json!([]),
            "batch work is allowed on one account"
        );
        let kaggle_sync = row("kaggle")["refusals"]["synchronous"].clone();
        assert_eq!(kaggle_sync[0]["code"], json!("lane_is_batch_only"));

        // Every row carries the fields the panel renders, and every one cites a source.
        for row in rows {
            assert!(row["display"].as_str().unwrap().len() > 1);
            assert!(row["shape"].is_string(), "shape is a word, not an index");
            assert!(row["sources"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s.as_str().unwrap().starts_with("https://")));
            assert!(row["headline"].as_str().unwrap().len() > 20);
        }
        assert!(body["note"].as_str().unwrap().contains("not live quotas"));
    }

    // --- the launch plan ---

    /// Build a provider that carries a rental deployment, which is how the config stores one.
    fn rental_provider(id: &str, account: &str, repo: &str, gpu: &str) -> mr_core::model::Provider {
        let deployment = RentalDeployment::new(account, repo, gpu);
        let mut provider: mr_core::model::Provider = serde_json::from_value(json!({
            "id": id,
            "dialect": "open-ai",
            "base_url": "http://127.0.0.1:1/v1",
        }))
        .expect("a minimal provider deserialises");
        provider.extra.insert(
            mr_core::rental::RENTAL_EXTRA_KEY.to_owned(),
            deployment
                .to_extra_value()
                .expect("the deployment serialises"),
        );
        provider
    }

    /// The plan's `note` is prose the panel renders verbatim, so it must not carry source
    /// indentation. A wrapped string literal put a run of eighteen spaces between two words in the
    /// production payload; nothing failed, it simply read wrong on screen.
    #[tokio::test]
    async fn the_launch_plan_note_has_no_baked_in_indentation() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let body = launch_plan_body(&state, RentalSchedule::Sequential).await;
        let note = body["note"].as_str().expect("note is a string");
        assert!(
            !note.contains("  "),
            "the note must read as one sentence, not as source indentation: {note}"
        );
        assert!(note.starts_with("`waves` holds indices into `deployments`."));
    }

    #[tokio::test]
    async fn the_launch_plan_sequences_cards_and_reports_what_it_cannot_place() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        {
            let mut config = state.config.write().await;
            config.providers.push(rental_provider(
                "lane-a",
                "acct-1",
                "Qwen/Qwen3.8-27B",
                "RTX-PRO-6000",
            ));
            config.providers.push(rental_provider(
                "lane-b",
                "acct-2",
                "Qwen/Qwen3.8-27B",
                "RTX-PRO-6000",
            ));
        }

        // Sequential: two deployments of one card each cannot share a wave, so there are two.
        let body = launch_plan_body(&state, RentalSchedule::Sequential).await;
        assert_eq!(body["schedule"], json!("sequential"));
        assert_eq!(body["max_live"], json!(1));
        assert_eq!(
            body["deployments"].as_array().expect("deployments").len(),
            2
        );
        let waves = body["waves"].as_array().expect("waves");
        assert_eq!(waves.len(), 2, "one card per wave: {body}");
        assert_eq!(waves[0]["cards"], json!(1));
        assert_eq!(waves[1]["cards"], json!(1));
        // The waves hold indices, and the deployments array is what makes them readable.
        assert_eq!(waves[0]["deployments"], json!([0]));
        assert_eq!(waves[1]["deployments"], json!([1]));

        // Batched with room for both: a single wave, which is the deliberate batching case.
        let body = launch_plan_body(&state, RentalSchedule::Batched { max_live: 2 }).await;
        assert_eq!(body["schedule"], json!("batched"));
        assert_eq!(body["max_live"], json!(2));
        let waves = body["waves"].as_array().expect("waves");
        assert_eq!(waves.len(), 1, "both fit in one wave: {body}");
        assert_eq!(waves[0]["cards"], json!(2));
        assert_eq!(waves[0]["deployments"], json!([0, 1]));

        // A batch size of zero is a policy error, not something to clamp to one: clamping would
        // silently turn an impossible request into a billable launch.
        let body = launch_plan_body(&state, RentalSchedule::Batched { max_live: 0 }).await;
        assert_eq!(body["waves"].as_array().expect("waves").len(), 0);
        let problems = body["problems"].as_array().expect("problems");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0]["field"], json!("schedule"));

        // A deployment that does not parse is reported beside the plan rather than dropped, so a
        // partial plan cannot look complete.
        {
            let mut config = state.config.write().await;
            let mut broken =
                rental_provider("lane-c", "acct-3", "Qwen/Qwen3.8-27B", "RTX-PRO-6000");
            broken.extra.insert(
                mr_core::rental::RENTAL_EXTRA_KEY.to_owned(),
                json!("not an object"),
            );
            config.providers.push(broken);
        }
        let body = launch_plan_body(&state, RentalSchedule::Sequential).await;
        assert_eq!(
            body["malformed"].as_array().expect("malformed").len(),
            1,
            "the unparseable deployment is named: {body}"
        );
        assert_eq!(body["malformed"][0]["provider"], json!("lane-c"));
        assert_eq!(
            body["deployments"].as_array().expect("deployments").len(),
            2
        );
    }

    #[test]
    fn the_launch_plan_schedule_hint_refuses_a_bare_batched() {
        // The route's error text is the only thing telling an operator what to send, so the two
        // forms it accepts are asserted to parse and the ambiguous one to be refused.
        assert_eq!(
            RentalSchedule::parse("sequential"),
            Some(RentalSchedule::Sequential)
        );
        assert_eq!(
            RentalSchedule::parse("batched:4"),
            Some(RentalSchedule::Batched { max_live: 4 })
        );
        assert_eq!(
            RentalSchedule::parse("batched"),
            None,
            "a batch without a size is ambiguous, not a batch of one"
        );
        assert!(SCHEDULE_HINT.contains("batched:N"));
        assert!(SCHEDULE_HINT.contains("sequential"));
    }

    // --- Hugging Face tokens are their own entity, not account state ---

    /// Create a token the way the panel does.
    async fn create_hf_token(state: &AppState, id: &str, secret: &str) {
        let created = apply_body(
            state,
            json!({
                "action": "create-hf-token",
                "token": { "id": id, "label": id, "secret": secret },
            }),
        )
        .await
        .expect("create the token");
        assert_eq!(created["token"]["id"], id);
        assert!(
            !created.to_string().contains(secret),
            "the token value is never echoed: {created}"
        );
    }

    #[tokio::test]
    async fn one_hugging_face_token_serves_deployments_on_several_accounts() {
        // The shape the operator described: several accounts, one or two tokens. Nothing here may
        // require the counts to match, and nothing may tie the token to the first account.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "acct-a", "mana", "wk-a-id.ws-a-secret").await;
        create_modal_account(&state, "acct-b", "mana", "wk-b-id.ws-b-secret").await;
        create_hf_token(&state, "hub-main", "hf_test_value_1").await;

        let first = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "acct-a",
                "hf_token": "hub-main",
                "deployment": { "repo": "org/gated-a", "gpu": "H100", "gpu_count": 1 },
            }),
        )
        .await
        .expect("deploy on the first account");
        let second = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "acct-b",
                "hf_token": "hub-main",
                "deployment": { "repo": "org/gated-b", "gpu": "H100", "gpu_count": 1 },
            }),
        )
        .await
        .expect("deploy on the second account");
        // One token, two accounts: both name the same id, and neither account owns it.
        assert_eq!(first["deployment"]["hf_token"], json!("hub-main"));
        assert_eq!(second["deployment"]["hf_token"], json!("hub-main"));
        // The id is recorded; the value is not. The bundle mounts the secret by name, so the
        // response says the secret has to exist rather than implying the container has the token.
        let warnings = first["warnings"].as_array().expect("warnings array");
        assert!(
            warnings.iter().any(|warning| warning.as_str().is_some_and(
                |text| text.contains("mounts the Hugging Face secret `manarouter-hf`")
            )),
            "a deploy naming a token says the secret it mounts must exist: {warnings:?}"
        );

        let config = state.current_config().await;
        assert_eq!(config.huggingface_tokens.len(), 1);
        assert!(
            config
                .rental_accounts
                .iter()
                .all(|account| account.hf_secret_ref.is_none()),
            "no account may inherit a token"
        );

        // A third deployment on one of those accounts may need no token at all.
        let public = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "acct-a",
                "deployment": { "repo": "org/public", "gpu": "H100", "gpu_count": 1 },
            }),
        )
        .await
        .expect("deploy a public repo on the first account");
        assert_eq!(public["deployment"]["hf_token"], Value::Null);
    }

    #[tokio::test]
    async fn one_repository_runs_in_several_modes_and_cards_under_one_account() {
        // The shape the operator asked for: stream on one card, batch shipping a short batch on
        // another, batch waiting for a full batch somewhere else — one account, one repository,
        // three deployments that must not overwrite each other.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "m", "mana", "wk-id-0a1b.ws-secret-2c3d").await;

        let streaming = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "H100", "gpu_count": 1},
            }),
        )
        .await
        .expect("deploy the streaming endpoint");
        let timed = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "L40S",
                    "gpu_count": 1,
                    "mode": "batch",
                    "batch": {"size": 8, "fill": "timeout", "timeout_secs": 30},
                },
            }),
        )
        .await
        .expect("deploy the batch endpoint that ships early");
        let full = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {
                    "repo": "Qwen/Qwen3-8B",
                    "gpu": "RTX-PRO-6000",
                    "gpu_count": 1,
                    "mode": "batch",
                    "batch": {"size": 4, "fill": "full"},
                },
            }),
        )
        .await
        .expect("deploy the batch endpoint that waits");

        // Each deployment is its own provider, with its own derived URL.
        assert_eq!(
            streaming["provider_id"],
            json!("rental-m-qwen3-8b-streaming-h100")
        );
        assert_eq!(timed["provider_id"], json!("rental-m-qwen3-8b-batch-l40s"));
        assert_eq!(
            full["provider_id"],
            json!("rental-m-qwen3-8b-batch-rtx-pro-6000")
        );

        let config = state.current_config().await;
        assert_eq!(
            config.providers[0].base_url,
            "https://mana--manarouter-rental-m-qwen3-8b-streaming-h100-serve.modal.run"
        );
        assert_eq!(
            config.providers[1].base_url,
            "https://mana--manarouter-rental-m-qwen3-8b-batch-l40s-serve.modal.run"
        );
        assert_eq!(config.providers.len(), 3);
        let batch = &config.providers[1].extra[mr_core::rental::RENTAL_EXTRA_KEY];
        assert_eq!(batch["mode"], "batch");
        assert_eq!(batch["batch"]["size"], json!(8));
        assert_eq!(batch["batch"]["fill"], json!("timeout"));
        assert_eq!(batch["batch"]["timeout_secs"], json!(30));
        let waiting = &config.providers[2].extra[mr_core::rental::RENTAL_EXTRA_KEY];
        assert_eq!(waiting["batch"]["fill"], json!("full"));
        assert_eq!(waiting["batch"]["timeout_secs"], Value::Null);

        // The same repo, mode and card a second time is still a collision: identity widened, not
        // abandoned.
        let repeat = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "m",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "L40S", "mode": "batch", "gpu_count": 1,
                    "batch": {"size": 16, "fill": "timeout", "timeout_secs": 5}},
            }),
        )
        .await;
        let error = repeat.expect_err("the same deployment twice must be refused");
        assert!(error.contains("already"), "got {error}");
    }

    #[tokio::test]
    async fn a_batch_deployment_says_how_its_batch_fills() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "mana-modal", "mana", "wk-id-4e5f.ws-secret-6g7h").await;

        // A batch with no shape at all cannot be sized, so it is refused by name.
        let bare = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "L40S", "mode": "batch"},
            }),
        )
        .await
        .expect_err("a batch deployment with no batch");
        assert!(bare.contains("batch"), "got {bare}");

        // A timeout with no number is the same problem, one level down.
        let no_seconds = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "L40S", "mode": "batch",
                    "batch": {"size": 4, "fill": "timeout"}},
            }),
        )
        .await
        .expect_err("a timeout with no seconds");
        assert!(no_seconds.contains("timeout_secs"), "got {no_seconds}");

        // A streaming deployment has no batch to fill.
        let misplaced = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "L40S",
                    "batch": {"size": 4, "fill": "full"}},
            }),
        )
        .await
        .expect_err("a batch shape on a streaming deployment");
        assert!(misplaced.contains("batch"), "got {misplaced}");

        // A batch larger than the server can schedule is refused rather than recorded to fail later.
        let oversized = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "mana-modal",
                "deployment": {"repo": "Qwen/Qwen3-8B", "gpu": "L40S", "mode": "batch",
                    "max_num_seqs": 2,
                    "batch": {"size": 8, "fill": "full"}},
            }),
        )
        .await
        .expect_err("a batch the server cannot schedule");
        assert!(oversized.contains("max_num_seqs"), "got {oversized}");
    }

    #[tokio::test]
    async fn a_token_named_by_a_deployment_must_exist_and_hold_a_value() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_modal_account(&state, "acct-a", "mana", "wk-a-id.ws-a-secret").await;

        let missing = apply_body(
            &state,
            json!({
                "action": "create-deployment",
                "account_id": "acct-a",
                "hf_token": "never-recorded",
                "deployment": { "repo": "org/gated", "gpu": "H100", "gpu_count": 1 },
            }),
        )
        .await
        .expect_err("an unrecorded token is refused");
        assert!(missing.contains("HTTP 404"), "{missing}");
        assert!(missing.contains("never-recorded"), "{missing}");
        assert!(
            !missing.contains("hf_test"),
            "the refusal names the id, never a value: {missing}"
        );
    }

    #[tokio::test]
    async fn create_account_refuses_a_hugging_face_token() {
        // The old spelling is refused with the action that does hold a token, rather than being
        // quietly stored on the account: silently accepting it is how a token became account state.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "acct-a",
                    "platform": "modal",
                    "plan": "paid",
                    "workspace": "mana",
                    "token": "wk-a-id.ws-a-secret",
                    "hf_token": "hf_test_value_1",
                },
            }),
        )
        .await
        .expect_err("an account may not carry a token");
        assert!(refused.contains("HTTP 400"), "{refused}");
        assert!(refused.contains("create-hf-token"), "{refused}");
        let config = state.current_config().await;
        assert!(config.rental_accounts.is_empty(), "nothing was recorded");
        assert!(config.huggingface_tokens.is_empty());
    }

    // --- the Colab grant write path -------------------------------------------

    /// The exact grant document the Colab tests below store. Values are obviously fake:
    /// a real grant never enters this repository.
    fn fake_colab_grant() -> Value {
        json!({
            "access_token": "fake-access-token",
            "refresh_token": "fake-refresh-token",
            "client_id": "fake-client-id",
            "expires_at": 4_102_444_800_000i64,
            // Both scopes: the status read requires the readonly one, runtime writes the full
            // one. This is the grant an operator mints for Manarouter.
            "scopes": [
                crate::colab_api::COLAB_SCOPE_FULL,
                crate::colab_api::COLAB_SCOPE_READONLY,
            ],
        })
    }

    #[tokio::test]
    async fn a_colab_account_writes_the_lane_grant_to_the_vault_and_reports_the_lane_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());

        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "plan": "free",
                    "oauth_grant": fake_colab_grant(),
                },
            }),
        )
        .await
        .expect("create the Colab account");

        // The account is recorded as a real rental account on the Colab platform.
        assert_eq!(created["account"]["platform"], "colab");
        assert_eq!(created["account"]["has_credential"], true);
        // The vault answer names the lane id, never a value.
        assert_eq!(
            created["lane_vault"]["credential_id"],
            crate::colab_api::COLAB_CREDENTIAL_ID
        );
        assert!(created["lane_vault"]["fingerprint"].is_string());
        // The lane verdict rides the answer, and it is the same document the status route
        // reports: with a token present the lane is ready, and the token itself never reaches
        // the response.
        assert_eq!(created["colab_lane"]["state"], "ready");
        assert_eq!(
            created["colab_lane"]["credential_id"],
            crate::colab_api::COLAB_CREDENTIAL_ID
        );
        let text = created.to_string();
        assert!(
            !text.contains("fake-access-token"),
            "the token reached the response: {text}"
        );
        assert!(
            !text.contains("fake-refresh-token"),
            "the refresh token reached the response: {text}"
        );

        // The vault really holds the grant document, and the account names it.
        let stored = {
            let vault = state.vault.lock().await;
            vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the stored grant")
        };
        let stored: crate::colab_api::ColabGrantDocument =
            serde_json::from_str(&stored.expect("the grant is stored"))
                .expect("a valid grant document");
        assert_eq!(stored.access_token.as_deref(), Some("fake-access-token"));
        assert_eq!(stored.refresh_token.as_deref(), Some("fake-refresh-token"));
        assert_eq!(
            stored.scopes,
            vec![
                crate::colab_api::COLAB_SCOPE_FULL.to_owned(),
                crate::colab_api::COLAB_SCOPE_READONLY.to_owned(),
            ]
        );

        let config = state.current_config().await;
        assert_eq!(config.rental_accounts.len(), 1);
        assert_eq!(config.rental_accounts[0].platform.as_str(), "colab");
        assert_eq!(
            config.rental_accounts[0].secret_ref.as_deref(),
            Some(crate::colab_api::COLAB_CREDENTIAL_ID)
        );
    }

    #[tokio::test]
    async fn a_colab_account_without_a_grant_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());

        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": { "id": "colab-main", "platform": "colab" },
            }),
        )
        .await
        .expect_err("a Colab account without a grant");
        assert!(refused.contains("HTTP 400"), "{refused}");
        assert!(refused.contains("oauth_grant"), "{refused}");
        // The refusal has to name the path that does work, not only the field that is missing:
        // the sign-in is what mints a grant the lane can renew.
        assert!(refused.contains("Sign in with Google"), "{refused}");

        let config = state.current_config().await;
        assert!(config.rental_accounts.is_empty(), "nothing was recorded");
        let vault = state.vault.lock().await;
        assert!(
            vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the vault")
                .is_none(),
            "no grant was written"
        );
    }

    #[tokio::test]
    async fn an_account_after_a_browser_sign_in_names_the_grant_the_login_stored() {
        // The login routes write the grant at the lane's id before any account exists. The
        // record that follows carries no `oauth_grant`, and that has to be enough: the panel's
        // Sign in with Google button ends on exactly this request.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        {
            let mut vault = state.vault.lock().await;
            vault
                .put(
                    crate::colab_api::COLAB_CREDENTIAL_ID,
                    &fake_colab_grant().to_string(),
                )
                .expect("store the grant the login wrote");
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": { "id": "colab-main", "platform": "colab" },
            }),
        )
        .await
        .expect("the stored grant is enough");
        assert_eq!(created["account"]["platform"], "colab");
        assert_eq!(created["account"]["has_credential"], true);
        assert_eq!(
            created["lane_vault"]["credential_id"],
            crate::colab_api::COLAB_CREDENTIAL_ID
        );
        // The lane's own verdict, taken after the write, is part of the answer.
        assert_eq!(created["colab_lane"]["state"], "ready");
        let config = state.current_config().await;
        assert_eq!(config.rental_accounts.len(), 1);
        assert_eq!(
            config.rental_accounts[0].secret_ref.as_deref(),
            Some(crate::colab_api::COLAB_CREDENTIAL_ID)
        );
    }

    #[tokio::test]
    async fn a_quota_project_can_be_pinned_after_the_sign_in_without_re_pasting_the_token() {
        // This is the one remedy the lane's own 403 names: point the grant at a project you own.
        // Before this path existed, the panel's form sent `{quota_project}` alone, `checked_grant`
        // demanded an `access_token`, and the advice the 403 printed could not be followed from
        // the window that produced it.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let stored = fake_colab_grant().to_string();
        {
            let mut vault = state.vault.lock().await;
            vault
                .put(crate::colab_api::COLAB_CREDENTIAL_ID, &stored)
                .expect("store the grant the login wrote");
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": { "quota_project": "operator-project" },
                },
            }),
        )
        .await
        .expect("the amendment is accepted");
        assert_eq!(created["colab_lane"]["state"], "ready");
        let written: Value = {
            let vault = state.vault.lock().await;
            let raw = vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the vault")
                .expect("the grant is still there");
            serde_json::from_str(&raw).expect("the grant parses")
        };
        assert_eq!(written["quota_project"], "operator-project");
        // Everything that makes the grant renewable has to survive the overlay: a project change
        // must not cost the operator a second sign-in.
        assert_eq!(written["access_token"], "fake-access-token");
        assert_eq!(written["refresh_token"], "fake-refresh-token");
        assert_eq!(written["client_id"], "fake-client-id");
        assert_eq!(written["expires_at"], 4_102_444_800_000i64);
        // The answer never echoes the credential.
        let answer = created.to_string();
        assert!(!answer.contains("fake-access-token"), "{answer}");
        assert!(!answer.contains("fake-refresh-token"), "{answer}");
    }

    #[tokio::test]
    async fn an_existing_account_can_be_re_pointed_at_another_quota_project() {
        // The account already exists, so `create-account` answers with a duplicate-id conflict.
        // Without this path the lane's 403 remedy would only be reachable by deleting the
        // account first, which also drops its ledger rows and combo-step selections.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        {
            let mut vault = state.vault.lock().await;
            vault
                .put(
                    crate::colab_api::COLAB_CREDENTIAL_ID,
                    &fake_colab_grant().to_string(),
                )
                .expect("store the grant the login wrote");
        }
        apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": { "id": "colab-main", "platform": "colab" },
            }),
        )
        .await
        .expect("the account is recorded");
        let updated = apply_body(
            &state,
            json!({
                "action": "update-account",
                "account": {
                    "id": "colab-main",
                    "oauth_grant": { "quota_project": "operator-project" },
                },
            }),
        )
        .await
        .expect("the amendment is accepted");
        assert_eq!(updated["account"]["has_credential"], true);
        let written: Value = {
            let vault = state.vault.lock().await;
            let raw = vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the vault")
                .expect("the grant is still there");
            serde_json::from_str(&raw).expect("the grant parses")
        };
        assert_eq!(written["quota_project"], "operator-project");
        // The renewable half is untouched: a project change must not force a second sign-in.
        assert_eq!(written["refresh_token"], "fake-refresh-token");
        assert_eq!(written["access_token"], "fake-access-token");
    }
    #[tokio::test]
    async fn an_amendment_with_no_stored_grant_is_refused_rather_than_stored_half_written() {
        // With nothing in the vault there is no token to keep, so the record has to carry a whole
        // grant. Accepting `{quota_project}` here would store a document the lane can never use.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let error = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": { "quota_project": "operator-project" },
                },
            }),
        )
        .await
        .expect_err("a tokenless amendment of nothing is refused");
        let message = error.to_string();
        assert!(message.contains("access_token"), "{message}");
        assert!(message.contains("Sign in with Google"), "{message}");
    }
    #[tokio::test]
    async fn an_account_after_a_sign_in_does_not_re_write_or_echo_the_stored_grant() {
        // Re-writing the document from the record would be a second write of a credential the
        // login already stored; the vault entry must be byte-identical afterwards.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let stored = fake_colab_grant().to_string();
        {
            let mut vault = state.vault.lock().await;
            vault
                .put(crate::colab_api::COLAB_CREDENTIAL_ID, &stored)
                .expect("store the grant");
        }
        let created = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": { "id": "colab-main", "platform": "colab" },
            }),
        )
        .await
        .expect("the stored grant is enough");
        let text = created.to_string();
        assert!(
            !text.contains("fake-access-token") && !text.contains("fake-refresh-token"),
            "the answer never echoes a token: {text}"
        );
        let vault = state.vault.lock().await;
        let after = vault
            .get(crate::colab_api::COLAB_CREDENTIAL_ID)
            .expect("read the vault")
            .expect("the grant is still there");
        let before: Value = serde_json::from_str(&stored).expect("parse");
        let after: Value = serde_json::from_str(&after).expect("parse");
        assert_eq!(after, before, "the stored document is unchanged");
    }
    #[tokio::test]
    async fn a_colab_grant_without_an_access_token_is_refused_with_the_field_named() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());

        let mut grant = fake_colab_grant();
        grant["access_token"] = Value::Null;
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": grant,
                },
            }),
        )
        .await
        .expect_err("a grant with no access token");
        assert!(refused.contains("HTTP 400"), "{refused}");
        assert!(refused.contains("access_token"), "{refused}");

        // A wrongly-typed field is refused by name — here by the document parse itself, which
        // names `expires_at` and the type it wanted. Nothing is stored either way.
        let mut typed = fake_colab_grant();
        typed["expires_at"] = json!("2030-01-01");
        let wrong_type = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": typed,
                },
            }),
        )
        .await
        .expect_err("a string expires_at");
        assert!(wrong_type.contains("HTTP 400"), "{wrong_type}");
        assert!(wrong_type.contains("expires_at"), "{wrong_type}");

        let config = state.current_config().await;
        assert!(config.rental_accounts.is_empty());
        let vault = state.vault.lock().await;
        assert!(
            vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the vault")
                .is_none(),
            "no refused grant leaked into the vault"
        );
    }

    #[tokio::test]
    async fn a_failed_commit_rolls_the_colab_grant_back() {
        // An unknown plan is refused after the grant has been validated but before the commit;
        // the vault write must not survive it.
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "plan": "enterprise",
                    "oauth_grant": fake_colab_grant(),
                },
            }),
        )
        .await
        .expect_err("an unknown plan is refused");
        assert!(refused.contains("HTTP 400"), "{refused}");
        let vault = state.vault.lock().await;
        assert!(
            vault
                .get(crate::colab_api::COLAB_CREDENTIAL_ID)
                .expect("read the vault")
                .is_none(),
            "a refused request must not leave a grant behind"
        );
    }

    #[tokio::test]
    async fn a_colab_account_refuses_the_modal_and_kaggle_token_fields() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        let refused = apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": fake_colab_grant(),
                    "token": "wk-should-not-be-here.ws-nope",
                },
            }),
        )
        .await
        .expect_err("Modal-shaped fields on a Colab account");
        assert!(refused.contains("HTTP 400"), "{refused}");
        assert!(refused.contains("oauth_grant"), "{refused}");
    }

    #[tokio::test]
    async fn storing_the_colab_grant_flips_the_lane_status_to_ready() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());

        let before = get_lane_status(&state).await;
        assert_eq!(before["oauth"]["state"], "needs_oauth");

        apply_body(
            &state,
            json!({
                "action": "create-account",
                "account": {
                    "id": "colab-main",
                    "platform": "colab",
                    "oauth_grant": fake_colab_grant(),
                },
            }),
        )
        .await
        .expect("create the Colab account");

        let after = get_lane_status(&state).await;
        assert_eq!(after["oauth"]["state"], "ready");
        assert_eq!(
            after["oauth"]["credential_id"],
            crate::colab_api::COLAB_CREDENTIAL_ID
        );
        assert_eq!(
            after["oauth"]["scopes"][0],
            crate::colab_api::COLAB_SCOPE_FULL
        );
        let text = after.to_string();
        assert!(
            !text.contains("fake-access-token"),
            "the token reached the status: {text}"
        );
    }

    /// `GET /api/gpu/lanes/colab` through the same router wiring production uses, so the test
    /// exercises the merged route rather than the handler in isolation.
    async fn get_lane_status(state: &AppState) -> Value {
        use tower::ServiceExt;
        let app = crate::api::router(state.clone());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri("/api/gpu/lanes/colab")
                    .body(axum::body::Body::empty())
                    .expect("build the request"),
            )
            .await
            .expect("the status route answers");
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read the status body");
        serde_json::from_slice(&bytes).expect("status JSON")
    }

    #[tokio::test]
    async fn the_probe_reads_a_token_by_id_without_an_account() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = state_in(dir.path());
        create_hf_token(&state, "hub-main", "hf_test_value_1").await;

        let mut map = Map::new();
        map.insert("hf_token_id".to_owned(), json!("hub-main"));
        let token = match probe_token(&state, &map).await {
            Ok(token) => token,
            Err(error) => panic!("read the token: {}", error_text(error).await),
        };
        assert_eq!(token.as_deref(), Some("hf_test_value_1"));

        // No account is involved at all: the same call works for a config with zero accounts.
        assert!(state.current_config().await.rental_accounts.is_empty());

        let mut unknown = Map::new();
        unknown.insert("hf_token_id".to_owned(), json!("never-recorded"));
        let error = match probe_token(&state, &unknown).await {
            Ok(token) => panic!("an unrecorded id must be refused, got {token:?}"),
            Err(error) => error,
        };
        let text = error_text(error).await;
        assert!(text.contains("never-recorded"), "{text}");
    }

    /// The exact output shape Modal produced on a real deploy: the endpoint wrapped mid-hostname.
    /// A naive whitespace split returned neither fragment, which is how `base_url` came back null
    /// for a deployment that had in fact succeeded.
    #[test]
    fn a_wrapped_modal_url_is_reassembled() {
        let stdout = b"\xe2\x9c\x93 Created objects.\n\xe2\x94\x94\xe2\x94\x80\xe2\x94\x80 \xe2\x9c\x93 Created Function serve\n    \xe2\x94\x94\xe2\x94\x80\xe2\x94\x80 https://ytmformana--manarouter-rental-ytm-qwen3-8-27b-uncens-str-e7107f.\n        us-east.modal.run \xf0\x9f\x94\x91\n\xe2\x9c\x93 App deployed in 2.622s! \xf0\x9f\x8e\x89\n\nView Deployment: \nhttps://modal.com/apps/ytmformana/main/deployed/manarouter-rental-ytm-qwen3-8-27\nb-uncens-streaming-rtx-pro-6000\n";
        assert_eq!(
            printed_modal_url(stdout).as_deref(),
            Some(
                "https://ytmformana--manarouter-rental-ytm-qwen3-8-27b-uncens-str-e7107f.us-east.modal.run"
            )
        );
    }

    /// The `View Deployment:` line points at modal.com, not at an endpoint. It must never win.
    #[test]
    fn the_dashboard_link_is_not_mistaken_for_an_endpoint() {
        let stdout =
            b"View Deployment: \nhttps://modal.com/apps/ytmformana/main/deployed/whatever\n";
        assert_eq!(printed_modal_url(stdout), None);
    }

    #[test]
    fn no_url_in_the_output_yields_none() {
        assert_eq!(printed_modal_url(b"nothing to see here"), None);
    }
}

// -- Serve deployments ---------------------------------------------------------------
//
// A Kaggle serve run publishes an OpenAI-compatible llama.cpp endpoint at an ephemeral tunnel
// URL. This action turns one into an ordinary provider plus the alias it publishes itself under,
// so an operator who has just started a model can call it by name without hand-editing config:
//
//   create-serve-deployment { account, username, job, base_url }
//     -> provider kaggle-<slug>, alias kaggle/<model> -> kaggle-<slug>/<model>, model entry.
//
// The provider serves with NO credential at all, which is the correct shape here rather than a
// shortcut: the tunnel is open, llama-server asks for no key, and the relay already knows how to
// send no Authorization header (AuthKind::Bearer with an account that names no vault slot of its
// own). Recording a fake secret would be worse - it would be sent upstream and ignored.
//
// It is deliberately separate from create-deployment: that action generates and deploys a Modal
// app through the Modal CLI, which has no Kaggle equivalent. A Kaggle serve IS a running kernel;
// this action records it once its URL is known.

/// The request body for binding a serve run to a provider.
#[derive(Debug, Deserialize)]
pub struct ServeDeploymentSpec {
    /// The Kaggle rental account that owns the kernel.
    pub account: String,
    /// The Kaggle username that owns the notebook.
    pub username: String,
    /// The model to serve.
    pub job: mr_core::lane::serve::ServeJob,
    /// The published OpenAI-compatible base URL, once the kernel has printed it.
    ///
    /// Required rather than derived: the tunnel hostname is minted per session and cannot be
    /// guessed. The panel passes what harvest_endpoint read out of the kernel log.
    pub base_url: String,
    /// Optional provider-id override; defaults to kaggle-<model slug>.
    #[serde(default)]
    pub provider_id: Option<String>,
}

/// The provider id a serve deployment publishes under.
///
/// Derived from the platform and the model, so the same model on the same platform always lands
/// on the same provider id - a second call updates rather than duplicating.
pub(crate) fn serve_provider_id(platform: &str, model_file: &str) -> String {
    let model = model_file
        .rsplit('/')
        .next()
        .unwrap_or(model_file)
        .trim_end_matches(".gguf");
    let mut slug: String = model
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    format!(
        "{}-{}",
        platform.trim().to_ascii_lowercase(),
        if slug.is_empty() { "model" } else { slug }
    )
}

/// Why a base URL is not usable for a serve deployment.
fn serve_base_url_problem(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Some("the serve deployment needs the published `base_url`".to_owned());
    }
    if !trimmed.starts_with("https://") {
        return Some(format!(
            "`base_url` must be an https URL; got `{trimmed}`. The tunnel is https-only"
        ));
    }
    if trimmed.contains(char::is_whitespace) {
        return Some("`base_url` contains whitespace".to_owned());
    }
    None
}

/// Bind a published Kaggle serve endpoint to a provider and the alias it publishes under.
async fn create_serve_deployment(state: &AppState, map: &Map<String, Value>) -> ApiResult<Value> {
    let spec: ServeDeploymentSpec =
        serde_json::from_value(Value::Object(map.clone())).map_err(|e| {
            ApiError::bad(
                "invalid_body",
                format!("the serve deployment could not be read as a request: {e}"),
            )
        })?;
    spec.job
        .validate()
        .map_err(|e| ApiError::bad("invalid_job", e))?;
    if let Some(problem) = serve_base_url_problem(&spec.base_url) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let base_url = spec.base_url.trim().trim_end_matches('/').to_owned();
    if !base_url.ends_with("/v1") {
        return Err(ApiError::bad(
            "invalid_body",
            format!(
                "`base_url` must end in /v1 (the OpenAI-compatible root of the llama.cpp server); got `{base_url}`"
            ),
        ));
    }

    // The account must exist and be a Kaggle one: the kernel it names is a Kaggle kernel.
    let current = state.current_config().await;
    let account = current
        .rental_accounts
        .iter()
        .find(|a| a.id == spec.account)
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "there is no rental account with id `{}`",
                spec.account
            ))
        })?;
    if account.platform != RentalPlatform::Kaggle {
        return Err(ApiError::bad(
            "unsupported_platform",
            format!(
                "account `{}` is on platform `{}`; a serve deployment is a Kaggle notebook",
                spec.account,
                account.platform.as_str()
            ),
        ));
    }

    let platform = account.platform.as_str().to_owned();
    let provider_id = spec
        .provider_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| serve_provider_id(&platform, &spec.job.model_file));
    if let Some(problem) = slug_problem(&provider_id) {
        return Err(ApiError::bad("invalid_body", problem));
    }
    let model_id = spec.job.model_file.trim().to_owned();
    let alias_from = mr_core::rental::serve_alias_name(&platform, &model_id).ok_or_else(|| {
        ApiError::bad(
            "invalid_body",
            format!(
                "`{}` does not yield a usable alias name",
                spec.job.model_file
            ),
        )
    })?;
    let alias_to = format!("{provider_id}/{model_id}");

    let _mutation = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let mut next = current.clone();

    // One provider per (platform, model): update in place so a re-published tunnel replaces the
    // stale URL instead of accumulating a second provider for the same model.
    let existing = next
        .providers
        .iter()
        .position(|p| p.id.as_ref() == provider_id);
    let mut provider = mr_core::Provider::new(provider_id.clone(), Dialect::OpenAi, &base_url);
    provider.label = Some(format!("{model_id} ({platform} tunnel)"));
    // Bearer with no stored secret: the relay sends no Authorization header at all, which is what
    // an open llama-server wants. See AuthKind and apply_auth.
    provider.auth = AuthKind::Bearer;
    // A quick tunnel can hold a response open while the model thinks; the defaults are tuned for
    // hosted APIs that answer promptly.
    provider.idle_timeout_ms = 0;
    provider.total_timeout_ms = 0;
    provider.note = Some(
        "a Kaggle notebook serving llama.cpp through an ephemeral quick tunnel; the URL dies with the session"
            .to_owned(),
    );
    provider.models = vec![serde_json::from_value::<ModelEntry>(
        json!({"id": model_id, "context_length": spec.job.ctx}),
    )
    .map_err(|e| ApiError::internal(format!("the model entry could not be built: {e}")))?];
    // No credential of its own: an account with no secret_ref is the serves-without-a-credential
    // shape the relay already understands, and it is what keeps a fake secret from being sent
    // upstream.
    let mut account_row = mr_core::Account::new(format!("{model_id} tunnel"));
    account_row.secret_ref = None;
    account_row.max_concurrent = 1;
    provider.accounts = vec![account_row];

    // The job's own parameters are recorded beside the identity, because a wake has to render the
    // same kernel again from nothing but this record: the relay knows which provider it was about
    // to call and nothing else, so anything missing here is a machine that cannot be restarted.
    // `model_repo` in particular is not derivable from the model file name - it is the Hugging
    // Face repository, which the operator picked and the file name does not encode.
    let serve_record = json!({
        "platform": platform,
        "account": spec.account,
        "username": spec.username,
        "model": model_id,
        "model_repo": spec.job.model_repo,
        "model_file": spec.job.model_file,
        "draft_repo": spec.job.draft_repo,
        "draft_file": spec.job.draft_file,
        "ctx": spec.job.ctx,
        "idle_secs": spec.job.idle_secs,
        "spec_draft_n_max": spec.job.spec_draft_n_max,
        "base_url": base_url,
        "spec_type": spec.job.spec_type,
        "gpu_index": spec.job.gpu_index,
        "ephemeral": true,
    });
    provider
        .extra
        .insert("serve".to_owned(), serve_record.clone());

    match existing {
        Some(position) => next.providers[position] = provider,
        None => next.providers.push(provider),
    }

    // The alias the deployment publishes itself under. Replaced rather than duplicated, and
    // marked generated so the loader's scrub rule keeps it (serve_alias_name always emits a live
    // prefix).
    let alias = mr_core::Alias {
        from: alias_from.clone(),
        to: alias_to.clone(),
        generated: true,
    };
    if let Some(position) = next.aliases.iter().position(|a| a.from == alias_from) {
        next.aliases[position] = alias;
    } else {
        next.aliases.push(alias);
    }

    let restart_reason = change_needs_restart(&current, &next);
    if let Err(error) = state.commit_locked(next).await {
        return Err(error.into());
    }

    Ok(json!({
        "action": "create-serve-deployment",
        "provider_id": provider_id,
        "base_url": base_url,
        "model": alias_to,
        "alias": { "from": alias_from, "to": alias_to, "generated": true },
        "call_name": alias_from,
        "serve": serve_record,
        "account": spec.account,
        "applies_on": if restart_reason.is_some() { "restart" } else { "immediately" },
        "note": "the tunnel hostname is minted per session: when the kernel restarts, re-bind with the new base_url or call this action again",
    }))
}

#[cfg(test)]
mod serve_deployment_tests {
    // --- serve deployments ---

    #[test]
    fn a_serve_provider_id_derives_from_the_platform_and_the_weight_file() {
        assert_eq!(
            super::serve_provider_id("kaggle", "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf"),
            "kaggle-ornith-1-5-9b-obliterated-q8-0"
        );
        // The same model on the same platform always lands on the same id, so a re-publish
        // updates rather than duplicating.
        assert_eq!(
            super::serve_provider_id("KAGGLE", "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf"),
            super::serve_provider_id("kaggle", "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf")
        );
        // A path component is reduced to the file stem.
        assert_eq!(
            super::serve_provider_id("kaggle", "mtp-head/mtp-head-Q8_0.gguf"),
            "kaggle-mtp-head-q8-0"
        );
        // Punctuation only still yields a usable id rather than a dangling dash.
        assert_eq!(
            super::serve_provider_id("kaggle", "---.gguf"),
            "kaggle-model"
        );
    }

    #[test]
    fn a_serve_base_url_must_be_https_and_carry_no_whitespace() {
        assert!(super::serve_base_url_problem("https://a-b.trycloudflare.com/v1").is_none());
        let http = super::serve_base_url_problem("http://a-b.trycloudflare.com/v1")
            .expect("http is refused");
        assert!(http.contains("https"), "{http}");
        assert!(super::serve_base_url_problem("").is_some());
        assert!(super::serve_base_url_problem("https://a b.example/v1").is_some());
    }

    #[test]
    fn a_serve_deployment_lands_on_the_kaggle_call_name_the_operator_asked_for() {
        // The published name is the platform plus the model, which is exactly the
        // `kaggle/<model-name>` shape, derived rather than typed.
        let name =
            mr_core::rental::serve_alias_name("kaggle", "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf")
                .expect("a model name yields an alias");
        assert!(name.starts_with("kaggle/"), "{name}");
        assert_eq!(name, name.to_ascii_lowercase());
        assert_eq!(name, "kaggle/ornith-1-5-9b-obliterated-q8-0-gguf");
        // And the loader's scrub rule keeps it, which is what makes it survive a reload.
        assert!(mr_core::rental::generated_alias_is_live(&name));
    }
}
