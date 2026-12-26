//! Claude Code's own Messages surface: the identity block and the fingerprint around it.
//!
//! The body is Anthropic Messages. A Claude **subscription** token (`sk-ant-oat01-…`) is not an API
//! key, though, and the Messages API validates that a request presenting one was made by the CLI:
//! the `system` field must begin with the CLI's own identity sentence —
//!
//! > [`IDENTITY`] — `You are Claude Code, Anthropic's official CLI for Claude.`
//!
//! — as the *first element* of the `system` array. Issue anthropics/claude-code#40515 records the
//! measurement this crate relies on: with an `sk-ant-oat-*` token,
//!
//! * `system: [{identity}, {caller's block}]` → `200`
//! * `system: "<identity>"` (the whole string equal to it) → `200`
//! * the identity concatenated into one block with the caller's text → `400`
//! * no `system` at all → `400 {"type":"error","error":{"type":"invalid_request_error","message":"Error"}}`
//!
//! `claude-haiku-4-5` is exempt from the check; `claude-opus-4-6` and `claude-sonnet-4-6` are not.
//! The exemption is not something a router can rely on, so [`with_identity`] applies to every
//! request and is idempotent: a body that already begins with the sentence is left as it is, which
//! is what makes a Claude Code client pointed at this relay work unchanged.
//!
//! ## Why this is a body rewrite and not a header
//!
//! The rest of the CLI's fingerprint *is* headers, and they live in `catalog/providers.toml` on the
//! `claude-code` template plus [`mr_core::published::claude`]: `Authorization: Bearer` rather than
//! `x-api-key`, [`ANTHROPIC_BETA`], [`ANTHROPIC_VERSION`], [`user_agent`] and `x-app: cli`. A
//! subscription token sent without them is refused before a model runs. But no header can make a
//! body carry a `system` block, which is why [`mr_core::Dialect::ClaudeCli`] exists as a dialect
//! instead of as an auth method on [`mr_core::Dialect::Anthropic`].
//!
//! ## What is *not* needed
//!
//! `metadata.user_id` is not required (the 200 in #40515 was produced without it), and neither is
//! the CLI's `x-stainless-*` client scaffolding: the surface validates the identity sentence and the
//! beta flag, not a byte-exact Stainless fingerprint. That is worth stating because the opposite is
//! widely repeated.

use bytes::Bytes;
use mr_core::quota::claude::CLAUDE_CODE_VERSION;
use serde_json::{Map, Value};

use crate::{anthropic, Result, TranslateCtx, TranslateError, TranslatedRequest};

/// The `system` sentence Claude Code sends first on every request, and the one a subscription token
/// is validated against. Character for character, including the period.
pub const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

// The wire constants are defined once, in `mr_core::published::claude`, because the login
// platform in `mr-core` sends the same `anthropic-version`/`anthropic-beta` pair on its token and
// profile calls. Re-exported here so the dialect's own call sites read as this module's.
pub use mr_core::published::claude::{ANTHROPIC_BETA, ANTHROPIC_VERSION, APP, APP_HEADER};

/// The `User-Agent` the CLI presents, built from the release pinned in
/// [`mr_core::quota::claude::CLAUDE_CODE_VERSION`] so the wire string and the documented version
/// cannot drift apart.
///
/// `external` is the channel and `cli` the entry point; a build distributed through an IDE says
/// `sdk-cli` there. The surface accepts either, and the plain CLI's own value is the honest one for
/// a relay request.
pub fn user_agent() -> String {
    format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)")
}

/// Rewrite an Anthropic Messages body so its `system` field begins with [`IDENTITY`].
///
/// Handles every shape the field takes:
///
/// * absent or `null` → `[{type: "text", text: IDENTITY}]`
/// * a string equal to [`IDENTITY`] → the same sentence as one text block (the shape the CLI itself
///   sends, so a request that already is a CLI request does not gain a duplicate)
/// * any other string → `[{identity block}, {type: "text", text: <the string>}]`, never concatenated
/// * an array → the identity block prepended unless element zero already *is* it
///
/// Anything else in `system` is a malformed request rather than something to guess at, so it is
/// refused with the same error a bad body gets. The rest of the document is untouched: `thinking`,
/// cache markers, `tool_use` blocks and sampling fields all survive, which is the point of editing
/// one field instead of translating the body.
pub fn with_identity(body: &[u8]) -> Result<Bytes> {
    let mut value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: e.to_string(),
        })?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: "the request body is not a JSON object".to_owned(),
        })?;

    let identity_block = text_block(IDENTITY);
    match object.remove("system") {
        None | Some(Value::Null) => {
            object.insert("system".to_owned(), Value::Array(vec![identity_block]));
        }
        Some(Value::String(text)) if text == IDENTITY => {
            object.insert("system".to_owned(), Value::Array(vec![identity_block]));
        }
        Some(Value::String(text)) => {
            object.insert(
                "system".to_owned(),
                Value::Array(vec![identity_block, text_block(&text)]),
            );
        }
        Some(Value::Array(mut blocks)) => {
            let already_first = blocks
                .first()
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
                == Some(IDENTITY);
            if !already_first {
                blocks.insert(0, identity_block);
            }
            object.insert("system".to_owned(), Value::Array(blocks));
        }
        Some(_) => {
            return Err(TranslateError::MalformedRequest {
                dialect: "anthropic",
                detail: "`system` must be a string or an array of content blocks".to_owned(),
            });
        }
    }

    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: format!("the request body could not be re-encoded: {e}"),
        })
}

/// One plain text content block.
fn text_block(text: &str) -> Value {
    let mut block = Map::new();
    block.insert("type".to_owned(), Value::String("text".to_owned()));
    block.insert("text".to_owned(), Value::String(text.to_owned()));
    Value::Object(block)
}

/// Remove the claude.ai-origin body extensions the public Messages API refuses.
///
/// A real Claude Code CLI request is built for the claude.ai gateway, whose Messages schema is
/// wider than `api.anthropic.com/v1/messages`. Two extensions matter, each observed as a hard
/// `400 …: Extra inputs are not permitted` when the subscription surface forwards the body
/// unedited:
///
/// * `thinking: {type: "adaptive", budget_tokens: …}` — the newer adaptive shape carries **no**
///   budget on the public schema; a budget paired with `adaptive` is rejected outright. The
///   budget keys are dropped and `{type: "adaptive"}` kept, which the API answers with the
///   model's own default effort (the same answer Claude Code gets on the default path). A manual
///   `{type: "enabled", budget_tokens}` block is respected and left alone: the CLI still sends
///   it for pre-adaptive models.
/// * `output_config` inside a **message** — a per-turn steering block the gateway accepts and the
///   public schema does not name (observed as `messages.1.output_config: Extra inputs are not
///   permitted`). Dropped; the **top-level** `output_config` stays, because the public schema
///   accepts it and it is where effort steering lives.
/// * `context_management` — the CLI's mid-turn compaction control, rejected the same way
///   (`context_management: Extra inputs are not permitted`, observed on the CLI's auxiliary
///   calls). Dropped: the public schema does not name it, and the CLI behaves without it as it
///   does against the public API directly.
/// * `context_management` — the CLI's context-compaction control block, observed as hard-400'd
///   alongside the others (`context_management: Extra inputs are not permitted`) on the CLI's
///   auxiliary calls. Dropped: the public schema does not name it, and the CLI degrades to its
///   default (never compacting mid-turn) exactly as it does against the public API directly.
///
/// The pass is idempotent and touches nothing else, so a body rebuilt on a retry is byte-stable
/// apart from key order.
pub fn sanitize_cli_extensions(body: &[u8]) -> Result<Bytes> {
    sanitize_cli_extensions_at(body, None)
}

/// [`sanitize_cli_extensions`], plus effort steering: when the route pins a reasoning level and
/// the body asks for adaptive thinking, the level is written as `output_config.effort` — the
/// one knob the adaptive schema exposes (its own 400 names the pair: "use thinking.type.adaptive
/// and output_config.effort"). A level the API does not list is left unset rather than guessed;
/// the model then answers at its default, which is what an unnamed level means anyway.
pub fn sanitize_cli_extensions_at(body: &[u8], level: Option<&str>) -> Result<Bytes> {
    let mut value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: e.to_string(),
        })?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: "the request body is not a JSON object".to_owned(),
        })?;

    let adaptive = matches!(
        object.get("thinking").map(Value::as_object),
        Some(Some(thinking)) if thinking.get("type").and_then(Value::as_str) == Some("adaptive")
    );
    if let Some(Value::Object(thinking)) = object.get_mut("thinking") {
        if thinking.get("type").and_then(Value::as_str) == Some("adaptive") {
            thinking.remove("budget_tokens");
            thinking.remove("max_tokens");
        }
    }
    if adaptive {
        if let Some(level) = level {
            if matches!(level, "low" | "medium" | "high" | "xhigh" | "max") {
                let output = object
                    .entry("output_config")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(output) = output {
                    output.insert("effort".to_owned(), Value::String(level.to_owned()));
                }
            }
        }
    }
    object.remove("context_management");
    if let Some(Value::Array(messages)) = object.get_mut("messages") {
        for message in messages.iter_mut() {
            if let Value::Object(message) = message {
                message.remove("output_config");
            }
        }
    }

    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: format!("the request body could not be re-encoded: {e}"),
        })
}

/// The effort names the public Messages API answers, from the router's own ladder.
///
/// `minimal` floors at `low` and `ultra` ceilings at `max` for the same reason the OpenAI-shaped
/// dialects clamp their ladder: the tier does not exist upstream, and the nearest honest tier is
/// sent rather than a name the API refuses. `none` is not an effort at all — steering off is
/// expressed by not steering.
fn effort_name(level: &str) -> Option<&'static str> {
    match level {
        "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "ultra" | "max" => Some("max"),
        _ => None,
    }
}

/// Whether this model accepts **only** the adaptive thinking shape.
///
/// Ported from OmniRoute's model specs (MIT): the 5.5 generation and Opus 4.7+ removed manual
/// extended thinking — `thinking: {type: "enabled", budget_tokens}` on them is a hard 400, and
/// the *only* accepted spelling is `type: "adaptive"` beside `output_config.effort`. Every model
/// before that generation still takes the manual budget, and sending `adaptive` *to them* is
/// equally a 400 — which is why this is a property of the model id, not of the dialect.
fn is_adaptive_thinking_only(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    let parts: Vec<&str> = id.split('-').collect();
    // claude-opus-4-7 and later: manual budgets are gone.
    if let Some(pos) = parts.iter().position(|part| *part == "opus") {
        let major = parts.get(pos + 1).and_then(|v| v.parse::<u32>().ok());
        let minor = parts.get(pos + 2).and_then(|v| v.parse::<u32>().ok());
        if let Some(major) = major {
            if major > 4 || (major == 4 && minor.is_some_and(|minor| minor >= 7)) {
                return true;
            }
        }
    }
    (parts.windows(2).any(|w| w == ["5", "5"])
        && (parts.contains(&"haiku") || parts.contains(&"sonnet")))
        || parts.contains(&"fable")
}

/// The per-attempt half of [`sanitize_cli_extensions`]: the reasoning tier resolved for this
/// route turns into `thinking: {type: "adaptive"}` plus `output_config.effort` — the pair the
/// API's own 400 names as the permitted spelling ("use thinking.type.adaptive and
/// output_config.effort"), and the only steering a v5.5 model accepts.
///
/// The relay runs this on every claude-cli attempt *after* fragment merging, because a
/// same-dialect CLI request is forwarded verbatim (no translation runs) and a compiled
/// `enabled`-budget fragment landing on an adaptive-only model is the exact hard-400 this module
/// exists to prevent. A client-stated `output_config.effort` wins: an explicit ask is never
/// overwritten. Returns the body unchanged when there is nothing to do, so the pass is cheap on
/// the default path.
pub fn steer_adaptive_effort(body: &[u8], model: &str, level: Option<&str>) -> Result<Bytes> {
    let adaptive_only = is_adaptive_thinking_only(model);
    let effort = level.and_then(effort_name);
    let mut value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: e.to_string(),
        })?;
    let Some(object) = value.as_object_mut() else {
        return Ok(Bytes::copy_from_slice(body));
    };

    // Either shape of steering the client stated itself stands: an adaptive block is kept as it
    // arrived (minus the budget keys the public schema refuses), a manual `enabled` budget on a
    // manual-thinking model is kept verbatim, and an explicit `output_config.effort` is never
    // overwritten.
    let client_steered_somewhere = object
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .is_some()
        || object
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            == Some("disabled");
    if client_steered_somewhere {
        return serde_json::to_vec(&value).map(Bytes::from).map_err(|e| {
            TranslateError::MalformedRequest {
                dialect: "anthropic",
                detail: format!("the request body could not be re-encoded: {e}"),
            }
        });
    }

    // The steering only applies where the model can read it.
    if !adaptive_only {
        return serde_json::to_vec(&value).map(Bytes::from).map_err(|e| {
            TranslateError::MalformedRequest {
                dialect: "anthropic",
                detail: format!("the request body could not be re-encoded: {e}"),
            }
        });
    }
    let Some(effort) = effort else {
        // No steerable tier resolved: leave the body to the model's own default.
        return serde_json::to_vec(&value).map(Bytes::from).map_err(|e| {
            TranslateError::MalformedRequest {
                dialect: "anthropic",
                detail: format!("the request body could not be re-encoded: {e}"),
            }
        });
    };

    // Adaptive-only models refuse `enabled` budgets and `disabled` alike; the effort suffix is
    // how any requested tier is expressed here. A thinking field of any shape is normalised to
    // adaptive; with none, a pinned level opens one.
    let pinned = level.is_some();
    if !object.contains_key("thinking") && !pinned {
        return serde_json::to_vec(&value).map(Bytes::from).map_err(|e| {
            TranslateError::MalformedRequest {
                dialect: "anthropic",
                detail: format!("the request body could not be re-encoded: {e}"),
            }
        });
    }
    let thinking = object
        .entry("thinking")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(thinking) = thinking {
        thinking.clear();
        thinking.insert("type".to_owned(), Value::String("adaptive".to_owned()));
    }
    let output = object
        .entry("output_config")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(output) = output {
        output.insert("effort".to_owned(), Value::String(effort.to_owned()));
    }

    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: format!("the request body could not be re-encoded: {e}"),
        })
}

/// An Anthropic request from an Anthropic client, with the identity block added and the
/// claude.ai-only extensions taken back off.
///
/// This is the one pairing that needs a body rewrite even though the two dialects agree on the
/// shape, which is why it cannot be `Ok(None)` the way [`mr_core::Dialect::Zcode`] is.
pub fn from_anthropic_request(_ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    Ok(TranslatedRequest::json(sanitize_cli_extensions(
        &with_identity(body)?,
    )?))
}

/// An OpenAI client's request, translated to Messages and then given the identity block.
///
/// The translation's own choices — a path it names, a forced stream — are preserved: only the body
/// bytes are replaced.
pub fn from_openai_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let translated = anthropic::from_openai_request(ctx, body)?;
    Ok(TranslatedRequest {
        body: sanitize_cli_extensions(&with_identity(&translated.body)?)?,
        ..translated
    })
}
