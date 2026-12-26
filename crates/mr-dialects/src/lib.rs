//! # mr-dialects
//!
//! Translation between client dialects and upstream dialects.
//!
//! ## Why this crate is optional at runtime
//!
//! The dominant case in practice is a client speaking OpenAI Chat Completions routed to a provider
//! that also speaks OpenAI Chat Completions, or an Anthropic client routed to an Anthropic
//! provider. In that case **nothing here runs**: the relay forwards the original request bytes and
//! pipes the upstream response straight back. That is where the latency budget is won.
//!
//! Every entry point is therefore shaped so that "no work needed" is the cheapest and most obvious
//! outcome: [`translate_request`] returns `Ok(None)` to mean *forward the original bytes*, and
//! [`translate_response_body`] is never called at all when the dialects match.
//!
//! ## Layers
//!
//! * [`openai`] — the OpenAI Chat Completions pivot representation.
//! * [`anthropic`] — Anthropic Messages, both directions against the pivot.
//! * [`responses`] — the OpenAI Responses API, both directions against the pivot.
//! * [`google`] — Gemini `generateContent`.
//! * [`claudecli`] — the identity block Claude Code's own surface validates, prepended to a
//!   Messages body.
//! * [`commandcode`] — the Command Code CLI `alpha/generate` envelope and its private event stream.
//! * [`sse`] — framing helpers for `text/event-stream`, used by everything that streams.
//!
//! Translation is **hub-and-spoke with Chat Completions as the pivot**, matching both reference
//! routers, with one deliberate difference: a direct pair is preferred wherever it can be done
//! exactly. Pivoting twice loses information — an Anthropic `thinking` block has no OpenAI
//! equivalent and cannot survive the round trip — so direct pairs are used where they exist.

use bytes::Bytes;
use mr_core::{Dialect, RouteKind};
use serde_json::Value;

pub mod anthropic;
pub mod claudecli;
pub mod commandcode;
pub mod cursor;
pub mod freebuff;
pub mod google;
pub mod openai;
pub mod responses;
pub mod sse;
pub mod zcode;

/// Per-process storage for the Gemini thought signatures a client cannot carry itself.
mod thought;

/// Everything a translation needs that is not itself the body.
///
/// Passed by reference and never stored, so translating a request allocates nothing beyond the
/// output buffer.
#[derive(Debug, Clone, Copy)]
pub struct TranslateCtx<'a> {
    /// The client-facing route the request arrived on.
    pub route: RouteKind,
    /// The dialect the client speaks. Implied by `route`, but carried explicitly so a test or a
    /// proxy can exercise an unusual pairing without inventing a fake route.
    pub client_dialect: Dialect,
    /// The dialect of the provider being called.
    pub upstream_dialect: Dialect,
    /// The model id the upstream expects, after alias resolution.
    pub upstream_model: &'a str,
    /// Whether the client asked for a streamed response.
    pub client_streaming: bool,
    /// A stable identifier for this conversation, used for upstream prompt-cache affinity.
    pub session_id: Option<&'a str>,
}

impl<'a> TranslateCtx<'a> {
    /// A context for the common case.
    pub fn new(route: RouteKind, upstream_dialect: Dialect, upstream_model: &'a str) -> Self {
        Self {
            route,
            client_dialect: route.client_dialect(),
            upstream_dialect,
            upstream_model,
            client_streaming: false,
            session_id: None,
        }
    }

    /// Whether the request can be forwarded untouched.
    ///
    /// This is a *necessary* condition, not a sufficient one: a dialect can match while a route
    /// still needs header or model-name rewriting, which the relay handles without touching the
    /// body.
    #[inline]
    pub fn is_passthrough(&self) -> bool {
        self.client_dialect.is_passthrough_to(self.upstream_dialect)
    }

    /// Whether the upstream will answer with `text/event-stream` regardless of what the client
    /// asked for, so a non-streaming client needs a synthesized JSON document.
    #[inline]
    pub fn upstream_forces_stream(&self) -> bool {
        self.upstream_dialect.force_stream()
    }
}

/// A request body rewritten for an upstream that speaks a different dialect.
#[derive(Debug, Clone)]
pub struct TranslatedRequest {
    /// The bytes to send upstream.
    pub body: Bytes,
    /// Content type to declare, always JSON for the dialects here.
    pub content_type: &'static str,
    /// Whether the upstream stream flag must be forced on.
    ///
    /// Codex and Command Code always stream; the relay sets this so the upstream request and the
    /// response handling agree with each other.
    pub force_stream: bool,
    /// A path to use instead of the provider's base URL plus the route's default path.
    ///
    /// Command Code's `/alpha/generate` and Google's `models/{model}:generateContent` do not follow
    /// the OpenAI path convention, so the translator names the path it needs.
    pub path_override: Option<String>,
}

impl TranslatedRequest {
    /// A JSON request body that needs no path change and no forced stream.
    pub fn json(body: impl Into<Bytes>) -> Self {
        Self {
            body: body.into(),
            content_type: "application/json",
            force_stream: false,
            path_override: None,
        }
    }
}

/// Why a translation could not be performed.
#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    /// The request body was not valid JSON, or not the shape the client dialect requires.
    #[error("malformed {dialect} request: {detail}")]
    MalformedRequest {
        /// The dialect that failed to parse.
        dialect: &'static str,
        /// What was wrong.
        detail: String,
    },

    /// The upstream body was not valid JSON, or not the shape the upstream dialect promises.
    #[error("malformed {dialect} response: {detail}")]
    MalformedResponse {
        /// The dialect that failed to parse.
        dialect: &'static str,
        /// What was wrong.
        detail: String,
    },

    /// The pairing is not implemented.
    ///
    /// The relay turns this into a `400` that names both dialects, rather than forwarding a body
    /// the upstream will reject with a confusing error.
    #[error("no translation from {from} to {to} for route {route}")]
    Unsupported {
        /// Client dialect.
        from: &'static str,
        /// Upstream dialect.
        to: &'static str,
        /// The route that was attempted.
        route: &'static str,
    },

    /// An SSE frame could not be interpreted.
    #[error("malformed SSE frame: {0}")]
    Sse(String),
}

/// The result type used throughout this crate.
pub type Result<T, E = TranslateError> = std::result::Result<T, E>;

/// Rewrite a client request body for an upstream that speaks a different dialect.
///
/// Returns `Ok(None)` when the body can be forwarded **verbatim**, which is the fast path and the
/// common case. Callers must treat `None` as "send the original bytes", never as an error, and must
/// not re-serialise the body in that case.
pub fn translate_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Option<TranslatedRequest>> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        // Identical dialects: nothing to do.
        (a, b) if a.is_passthrough_to(b) => Ok(None),

        // GitHub Copilot exposes an OpenAI-shaped chat surface once the bearer is attached, so an
        // OpenAI client needs no body translation for it. Antigravity sat on this line too and
        // was wrong there: its credential does not change the wire shape. `cloudcode-pa.googleapis.com`
        // speaks Gemini `generateContent` wrapped in `{model, request, userAgent, requestId}`, its
        // answers come back wrapped in `{"response": ...}`, and mr-core marks it neither
        // passthrough-able nor body-flag streaming (it always streams). It routes through the
        // google translator below instead — see `docs/providers/antigravity.md` and the request
        // body in `docs/12-oauth-antigravity.md` §5.
        (Dialect::OpenAi, Dialect::Copilot) => Ok(None),
        // Modal vLLM serves the OpenAI-compatible chat surface behind Modal-Key/Modal-Secret.
        (Dialect::OpenAi, Dialect::ModalVllm) => Ok(None),
        // The Anthropic half of this pair had no arm on ANY of the three functions: Unsupported
        // before a byte moved. Copilot's shape says it belongs here — `docs/providers/copilot.md`
        // gives `/chat/completions` as "OpenAI Chat Completions", and `catalog/providers.toml`
        // lists `dialect = "copilot"` under `id = "github-copilot"` with a `messages` capability,
        // i.e. Claude Code sessions are meant to reach it. It takes the same direct
        // Anthropic-to-OpenAI pair `(Anthropic, OpenAi)` uses below, not a double pivot.
        (Dialect::Anthropic, Dialect::Copilot) => {
            openai::from_anthropic_request(ctx, body).map(Some)
        }
        (Dialect::Anthropic, Dialect::ModalVllm) => {
            openai::from_anthropic_request(ctx, body).map(Some)
        }
        // ZCode's plan surface *is* Anthropic Messages — the app builds it with the AI SDK's
        // Anthropic client — so an Anthropic client's body is forwarded byte for byte, the way an
        // OpenAI client's is for Copilot above. The differences are the path, the headers and the
        // credential, and none of those live in a translated body. An OpenAI client still needs the
        // body converted, and `anthropic::from_openai_request` is the converter that names the
        // same `messages` path.
        (Dialect::Anthropic, Dialect::Zcode) => Ok(None),
        (Dialect::OpenAi, Dialect::Zcode) => anthropic::from_openai_request(ctx, body).map(Some),

        // Freecode's workspace inference surface is Anthropic Messages too: the release client
        // posts an Anthropic body to `/messages`, so an Anthropic client's body is forwarded byte
        // for byte and an OpenAI client's is converted. The proof and identity headers, not the
        // body, are what this dialect adds.
        (Dialect::Anthropic, Dialect::Freecode) => Ok(None),
        (Dialect::OpenAi, Dialect::Freecode) => {
            anthropic::from_openai_request(ctx, body).map(Some)
        }

        // Claude Code's surface is Anthropic Messages with one *body* requirement the API shape
        // does not have: the `system` field must open with the CLI's identity sentence when the
        // credential is a subscription token. So the Anthropic pairing is a rewrite rather than
        // `Ok(None)`, and the OpenAI pairing is the Messages translation followed by the same
        // rewrite. `claudecli` explains which measurement this rests on.
        (Dialect::Anthropic, Dialect::ClaudeCli) => {
            claudecli::from_anthropic_request(ctx, body).map(Some)
        }
        (Dialect::OpenAi, Dialect::ClaudeCli) => {
            claudecli::from_openai_request(ctx, body).map(Some)
        }

        (Dialect::OpenAi, Dialect::Anthropic) => {
            anthropic::from_openai_request(ctx, body).map(Some)
        }
        (Dialect::Anthropic, Dialect::OpenAi) => {
            openai::from_anthropic_request(ctx, body).map(Some)
        }

        // Plain Gemini, Cloud Code and the AI Studio surface are the same inference shape.
        // `google::from_pivot_request` picks `models/{model}:generateContent` or the `v1internal:`
        // envelope off the upstream dialect, so all three pairings land on the same translator.
        (Dialect::OpenAi, Dialect::Google)
        | (Dialect::Anthropic, Dialect::Google)
        | (Dialect::OpenAi, Dialect::Antigravity)
        | (Dialect::Anthropic, Dialect::Antigravity)
        // The AI Studio surface is the same shape again — same path, same body, same
        // `x-goog-api-key` header. What differs is its `thinkingConfig` rules, and those live in
        // the reasoning fragment (`mr_core::snapshot`), not in the translation.
        | (Dialect::OpenAi, Dialect::GoogleAiStudio)
        | (Dialect::Anthropic, Dialect::GoogleAiStudio) => {
            google::from_pivot_request(ctx, body).map(Some)
        }

        (Dialect::OpenAi, Dialect::CommandCodeGo)
        | (Dialect::Anthropic, Dialect::CommandCodeGo) => {
            commandcode::from_pivot_request(ctx, body).map(Some)
        }

        (Dialect::OpenAi, Dialect::Codex) | (Dialect::Anthropic, Dialect::Codex) => {
            responses::from_pivot_request(ctx, body).map(Some)
        }

        // Cursor has no OpenAI-shaped HTTP surface at all: the run request is a protobuf frame on a
        // bidirectional stream, which the transport builds (`cursor_transport`). What it *does* have
        // is a single text prompt, and both client dialects can be reduced to one — so an Anthropic
        // client is translated to the same OpenAI-shaped body an OpenAI client sends and the
        // transport frames that. Without the Anthropic arm the response translators below would be
        // dead code reachable only by an OpenAI client.
        (Dialect::Anthropic, Dialect::Cursor) => {
            openai::from_anthropic_request(ctx, body).map(Some)
        }
        // An OpenAI client's chat body is *already* the shape `cursor::prepare_run` reads, so there
        // is nothing to rewrite and the bytes ride through, exactly as they do for Copilot and
        // Modal. Only the Anthropic half needed a conversion. This arm was missing, so every
        // OpenAI client — the ordinary case, and the route the panel's own test buttons use — was
        // refused with "no translation from openai to cursor for route chat.completions" before a
        // socket opened, even though the transport would have accepted the body unchanged.
        (Dialect::OpenAi, Dialect::Cursor) => Ok(None),

        // Freebuff's chat endpoint is OpenAI-shaped but session-gated: the transport (relay-side)
        // wraps each turn in the CLI's session/run/catalog prelude and the envelope is added by
        // `freebuff::envelope` inside the transport, where the session and catalog it needs live.
        // An OpenAI client's body is already the right pivot shape; an Anthropic client is
        // converted to that same OpenAI shape first, exactly as for Cursor.
        (Dialect::Anthropic, Dialect::Freebuff) => {
            openai::from_anthropic_request(ctx, body).map(Some)
        }
        (Dialect::OpenAi, Dialect::Freebuff) => Ok(None),

        (from, to) => Err(TranslateError::Unsupported {
            from: from.as_str(),
            to: to.as_str(),
            route: ctx.route.as_str(),
        }),
    }
}

/// Rewrite a complete (non-streaming) upstream response body into the client's dialect.
///
/// Only called when the dialects differ. When they match, the relay pipes bytes and never reaches
/// this function.
pub fn translate_response_body(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        (Dialect::OpenAi, Dialect::Anthropic) => anthropic::to_openai_response(ctx, body),
        (Dialect::Anthropic, Dialect::OpenAi) => openai::to_anthropic_response(ctx, body),
        // Copilot's chat surface answers in OpenAI Chat JSON, so an OpenAI client's answer is
        // byte-identical — the generic passthrough guard below cannot carry this, because mr-core
        // allows it only for identical dialects — and an Anthropic client gets the same direct
        // OpenAI-to-Anthropic pair `(Anthropic, OpenAi)` uses. Without these arms a Copilot
        // round trip failed with Unsupported at the response even though the request succeeded.
        (Dialect::OpenAi, Dialect::Copilot) => Ok(Bytes::copy_from_slice(body)),
        (Dialect::Anthropic, Dialect::Copilot) => openai::to_anthropic_response(ctx, body),
        (Dialect::OpenAi, Dialect::ModalVllm) => Ok(Bytes::copy_from_slice(body)),
        (Dialect::Anthropic, Dialect::ModalVllm) => openai::to_anthropic_response(ctx, body),
        // Cursor's answer is SSE this crate rendered itself (`cursor::StreamState`), so the
        // non-streaming fold reads the same bytes the streaming client would have received. The
        // relay always renders a stream for Cursor because the agent endpoint has no JSON answer,
        // which is exactly what `to_pivot_response` expects.
        (Dialect::OpenAi, Dialect::Cursor) => cursor::to_pivot_response(ctx, body),
        (Dialect::Anthropic, Dialect::Cursor) => cursor::to_anthropic_response(ctx, body),
        // ZCode answers in Anthropic Messages JSON, so an Anthropic client's body is byte-identical
        // and an OpenAI client's goes through the same converter `(OpenAi, Anthropic)` uses.
        (Dialect::Anthropic, Dialect::Zcode) => Ok(Bytes::copy_from_slice(body)),
        (Dialect::OpenAi, Dialect::Zcode) => anthropic::to_openai_response(ctx, body),
        // Freecode answers in Anthropic Messages JSON, the same pairing as ZCode above.
        // Prune `[freecode:neon-summary]` markers from thought blocks on the way out.
        (Dialect::Anthropic, Dialect::Freecode) => {
            Ok(prune_freecode_neon_summary_bytes(body)
                .unwrap_or_else(|| Bytes::copy_from_slice(body)))
        }
        (Dialect::OpenAi, Dialect::Freecode) => {
            let pruned = prune_freecode_neon_summary_bytes(body);
            anthropic::to_openai_response(ctx, pruned.as_deref().unwrap_or(body))
        }
        // The reply is Anthropic Messages JSON either way; the identity block is request-side only.
        (Dialect::Anthropic, Dialect::ClaudeCli) => Ok(Bytes::copy_from_slice(body)),
        (Dialect::OpenAi, Dialect::ClaudeCli) => anthropic::to_openai_response(ctx, body),
        // `google::to_pivot_response` unwraps the Cloud Code `{response: {...}, traceId}`
        // envelope when the upstream is Antigravity, so every Gemini pairing answers here.
        (Dialect::OpenAi, Dialect::Google)
        | (Dialect::Anthropic, Dialect::Google)
        | (Dialect::OpenAi, Dialect::Antigravity)
        | (Dialect::Anthropic, Dialect::Antigravity)
        | (Dialect::OpenAi, Dialect::GoogleAiStudio)
        | (Dialect::Anthropic, Dialect::GoogleAiStudio) => google::to_pivot_response(ctx, body),
        (Dialect::OpenAi, Dialect::CommandCodeGo)
        | (Dialect::Anthropic, Dialect::CommandCodeGo) => commandcode::to_pivot_response(ctx, body),
        (Dialect::OpenAi, Dialect::Codex) | (Dialect::Anthropic, Dialect::Codex) => {
            responses::to_pivot_response(ctx, body)
        }
        // Freebuff answers in OpenAI Chat JSON and OpenAI SSE, rendered by the transport itself,
        // so an OpenAI client's body is byte-identical and an Anthropic client takes the ordinary
        // OpenAI-to-Anthropic adapters.
        (Dialect::OpenAi, Dialect::Freebuff) => Ok(Bytes::copy_from_slice(body)),
        (Dialect::Anthropic, Dialect::Freebuff) => openai::to_anthropic_response(ctx, body),
        // The OpenAI-wire passthroughs: Mistral's platform answers `content` as an array of
        // typed parts, which a string-reading client sees as no text at all. Array content is
        // nonstandard on every OpenAI-wire upstream, so normalizing it is meaning-preserving.
        (Dialect::OpenAi, Dialect::OpenAi) | (Dialect::OpenAi, Dialect::MistralVibeApi) => {
            Ok(normalize_openai_content(body).unwrap_or_else(|| Bytes::copy_from_slice(body)))
        }
        _ if ctx.is_passthrough() => Ok(Bytes::copy_from_slice(body)),
        (from, to) => Err(TranslateError::Unsupported {
            from: from.as_str(),
            to: to.as_str(),
            route: ctx.route.as_str(),
        }),
    }
}

/// Rewrite a complete (non-streaming) upstream response body into the client's dialect.
///
/// Mistral's platform returns `message.content` and `delta.content` as an **array** of typed
/// parts — `{"type":"text","text":…}` for text, `{"type":"thinking","thinking":[…]}` for
/// reasoning. The OpenAI contract says `content` is a string, so a client reading it as one
/// sees nothing at all: the request "answered with no text". The text parts are therefore
/// joined into the string the OpenAI contract promises, and any thinking parts move to
/// `reasoning_content` (the OpenRouter/DeepSeek spelling) so the reasoning survives instead of
/// disappearing. Array content is nonstandard on every OpenAI-wire upstream — OpenAI itself
/// never emits it on chat completions — so normalizing is meaning-preserving for all of them.
///
/// Returns the re-encoded body when anything changed, else `None`.
pub fn normalize_openai_content(body: &[u8]) -> Option<Bytes> {
    // Fast byte scan avoids parsing JSON for ordinary responses and SSE token chunks:
    // we only need to parse when there is a nested content array (`[` appears twice) or an
    // alternative cache-hit spelling (`prompt_cache_hit_tokens`, `cache_read_...`, `cached_tokens`)
    // that should be surfaced under `usage.prompt_tokens_details.cached_tokens`.
    let has_nested_array = memchr::memchr_iter(b'[', body).nth(1).is_some();
    let has_alt_cache = std::str::from_utf8(body).ok().is_some_and(|text| {
        text.contains("prompt_cache_hit_tokens")
            || text.contains("cache_read_input_tokens")
            || text.contains("cache_read_tokens")
            || text.contains("cached_prompt_tokens")
            || text.contains("\"cached_tokens\"")
    });
    if !has_nested_array && !has_alt_cache {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let mut changed = false;
    if let Some(choices) = value.get_mut("choices").and_then(|v| v.as_array_mut()) {
        for choice in choices {
            for target in ["message", "delta"] {
                let Some(entry) = choice.get_mut(target).and_then(|v| v.as_object_mut()) else {
                    continue;
                };
                let Some(parts) = entry.get("content").and_then(|c| c.as_array()) else {
                    continue;
                };
                let mut text = String::new();
                let mut reasoning = String::new();
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(piece) = part.get("text").and_then(Value::as_str) {
                                text.push_str(piece);
                            }
                        }
                        Some("thinking") => {
                            // {"type":"thinking","thinking":[{"type":"text","text":…}]}
                            if let Some(pieces) = part.get("thinking").and_then(|t| t.as_array()) {
                                for piece in pieces {
                                    if let Some(piece) = piece.get("text").and_then(Value::as_str) {
                                        reasoning.push_str(piece);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let content = serde_json::Value::String(text);
                if entry.get("content") != Some(&content) {
                    entry.insert("content".into(), content);
                    changed = true;
                }
                if !reasoning.is_empty() && !entry.contains_key("reasoning_content") {
                    entry.insert("reasoning_content".into(), Value::String(reasoning));
                    changed = true;
                }
            }
        }
    }
    if has_alt_cache {
        if let Some(usage) = value.get_mut("usage").and_then(Value::as_object_mut) {
            let existing_cached = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64);
            if existing_cached.is_none() {
                let alt_cached = [
                    usage.get("prompt_cache_hit_tokens"),
                    usage.get("cache_read_input_tokens"),
                    usage.get("cache_read_tokens"),
                    usage.get("cached_tokens"),
                    usage
                        .get("prompt_tokens_details")
                        .and_then(|d| d.get("cache_read_tokens")),
                    usage
                        .get("prompt_tokens_details")
                        .and_then(|d| d.get("cached_prompt_tokens")),
                ]
                .into_iter()
                .flatten()
                .find_map(|v| {
                    v.as_u64().or_else(|| {
                        v.as_f64()
                            .filter(|f| f.is_finite() && *f >= 0.0)
                            .map(|f| f.round() as u64)
                    })
                });
                if let Some(cached) = alt_cached {
                    let details = usage
                        .entry("prompt_tokens_details")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(map) = details.as_object_mut() {
                        map.insert("cached_tokens".into(), Value::from(cached));
                        changed = true;
                    }
                }
            }
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

/// Translate one upstream SSE frame into zero or more client-dialect frames.
///
/// The input is a single complete frame's **data payload** with the `data:` prefix already
/// stripped. The output is a `Vec` because one upstream event can legitimately become several
/// client events.
///
/// Returning an empty `Vec` means "this frame carries nothing the client needs", which is the
/// correct handling for keep-alives and for event types the client's dialect has no equivalent for.
///
/// **Command Code is not driven through here.** Its stream state must be owned per stream, so the
/// relay uses [`commandcode::Translator`] for that dialect instead; see its documentation for the
/// corruption this avoids. Everything else still accumulates in the per-thread state that
/// [`reset_stream_state`] clears at a stream boundary.
pub fn translate_sse_data(ctx: &TranslateCtx<'_>, data: &str) -> Result<Vec<String>> {
    translate_sse_data_for(ctx, data, None)
}

/// Per-stream state for the SSE dialects that keep accumulation state between frames.
///
/// The relay used to reach for thread-locals here. Its runtime is multi-threaded, so two
/// answers in flight on one worker shared that state and corrupted each other. The relay now
/// owns one of these per stream; `None` keeps the thread-local path for frame-by-frame callers.
#[derive(Debug, Default)]
pub struct StreamState {
    /// Gemini/Cloud Code accumulation.
    pub google: google::GoogleStreamState,
    /// Anthropic-client accumulation (OpenAI upstream frames to Anthropic events).
    pub anthropic: Option<openai::AnthropicStreamState>,
    /// OpenAI-client accumulation (Anthropic upstream frames to Chat Completions chunks).
    pub openai: Option<openai::OpenAiStreamState>,
}

/// [`translate_sse_data`] against stream state the caller owns.
pub fn translate_sse_data_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    mut state: Option<&mut StreamState>,
) -> Result<Vec<String>> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        (Dialect::OpenAi, Dialect::Anthropic) => anthropic::sse_to_openai_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.openai
                    .get_or_insert_with(|| openai::OpenAiStreamState::new_for(ctx.upstream_model))
            }),
        ),
        (Dialect::Anthropic, Dialect::OpenAi) => openai::sse_to_anthropic_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.anthropic
                    .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model))
            }),
        ),
        // Same shapes as the response half: Copilot's stream is OpenAI SSE end to end, so the
        // frames ride through untouched for an OpenAI client and into the Anthropic adapter for
        // the rest. The adapter is driven against the state this stream owns (`state.anthropic`),
        // never the per-thread cell: a thread is not a stream, and two concurrent streams on one
        // worker would otherwise splice their blocks and tool calls together.
        (Dialect::OpenAi, Dialect::Copilot) => Ok(vec![data.to_owned()]),
        (Dialect::Anthropic, Dialect::Copilot) => openai::sse_to_anthropic_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.anthropic
                    .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model))
            }),
        ),
        (Dialect::OpenAi, Dialect::ModalVllm) => Ok(vec![data.to_owned()]),
        (Dialect::Anthropic, Dialect::ModalVllm) => openai::sse_to_anthropic_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.anthropic
                    .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model))
            }),
        ),
        // The Cursor state machine already renders OpenAI Chat Completions chunks, so the OpenAI
        // half is byte-identical and the Anthropic half is the ordinary OpenAI-to-Anthropic
        // adapter — driven per stream, for the same reason as Copilot above.
        (Dialect::OpenAi, Dialect::Cursor) => Ok(vec![data.to_owned()]),
        (Dialect::Anthropic, Dialect::Cursor) => openai::sse_to_anthropic_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.anthropic
                    .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model))
            }),
        ),
        // Anthropic SSE event names end to end: `message_start`, `content_block_delta`,
        // `ping`/keep-alives. `(OpenAi, Zcode)` is the same conversion as `(OpenAi, Anthropic)`,
        // again against the state this stream owns.
        (Dialect::Anthropic, Dialect::Zcode) => Ok(vec![data.to_owned()]),
        (Dialect::OpenAi, Dialect::Zcode) => anthropic::sse_to_openai_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.openai
                    .get_or_insert_with(|| openai::OpenAiStreamState::new_for(ctx.upstream_model))
            }),
        ),
        (Dialect::Anthropic, Dialect::Freecode) => Ok(prune_freecode_neon_summary_sse(data)
            .map(|cleaned| anthropic_sse_frame(&cleaned))
            .into_iter()
            .collect()),
        (Dialect::OpenAi, Dialect::Freecode) => {
            let Some(cleaned) = prune_freecode_neon_summary_sse(data) else {
                return Ok(Vec::new());
            };
            anthropic::sse_to_openai_for(
                ctx,
                &cleaned,
                state.as_mut().map(|s| {
                    s.openai.get_or_insert_with(|| {
                        openai::OpenAiStreamState::new_for(ctx.upstream_model)
                    })
                }),
            )
        }
        (Dialect::Anthropic, Dialect::ClaudeCli) => Ok(vec![data.to_owned()]),
        (Dialect::OpenAi, Dialect::ClaudeCli) => anthropic::sse_to_openai_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.openai
                    .get_or_insert_with(|| openai::OpenAiStreamState::new_for(ctx.upstream_model))
            }),
        ),
        (Dialect::OpenAi, Dialect::CommandCodeGo)
        | (Dialect::Anthropic, Dialect::CommandCodeGo) => commandcode::sse_to_pivot(ctx, data),
        // Cloud Code's stream frames carry the same `{"response": ...}` wrapper, unwrapped per
        // frame inside `google::sse_to_pivot`.
        (Dialect::OpenAi, Dialect::Google)
        | (Dialect::Anthropic, Dialect::Google)
        | (Dialect::OpenAi, Dialect::Antigravity)
        | (Dialect::Anthropic, Dialect::Antigravity)
        | (Dialect::OpenAi, Dialect::GoogleAiStudio)
        | (Dialect::Anthropic, Dialect::GoogleAiStudio) => {
            google::sse_to_pivot_for(ctx, data, state.as_mut().map(|s| &mut s.google))
        }
        (Dialect::OpenAi, Dialect::Codex) | (Dialect::Anthropic, Dialect::Codex) => {
            responses::sse_to_pivot(ctx, data)
        }
        // Freebuff streams OpenAI SSE rendered by the transport: the OpenAI client's frames ride
        // through, the Anthropic client takes the ordinary adapter.
        (Dialect::OpenAi, Dialect::Freebuff) => Ok(vec![data.to_owned()]),
        (Dialect::Anthropic, Dialect::Freebuff) => openai::sse_to_anthropic_for(
            ctx,
            data,
            state.as_mut().map(|s| {
                s.anthropic
                    .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model))
            }),
        ),
        // The OpenAI-wire passthroughs: Mistral's platform streams `delta.content` as an array
        // of typed parts, which a string-reading client sees as no text at all. Normalize each
        // frame to the string shape; frames of any other shape ride through untouched.
        (Dialect::OpenAi, Dialect::OpenAi) | (Dialect::OpenAi, Dialect::MistralVibeApi) => {
            Ok(vec![normalize_openai_content(data.as_bytes())
                .and_then(|normalized| String::from_utf8(normalized.to_vec()).ok())
                .unwrap_or_else(|| data.to_owned())])
        }
        _ if ctx.is_passthrough() => Ok(vec![data.to_owned()]),
        (from, to) => Err(TranslateError::Unsupported {
            from: from.as_str(),
            to: to.as_str(),
            route: ctx.route.as_str(),
        }),
    }
}

/// The `[DONE]` sentinel used by the OpenAI streaming protocol.
pub const SSE_DONE: &str = "[DONE]";

/// Forget every per-thread translator state this crate keeps.
///
/// These are keyed by nothing but the worker thread, and are only self-healing once a *terminal*
/// frame has been translated — so a stream that ends any other way (the upstream dies, the client
/// disconnects, the relay abandons the attempt) leaves its partial calls behind, and the next
/// stream on that thread inherits them. That is how a completed tool call can reappear, or how an
/// argument fragment can land in a call the client never saw opened.
///
/// **This is not sufficient for Command Code**, whose two concurrent streams on one worker thread
/// provably contaminated each other through exactly this cell; that dialect owns its state per
/// stream through [`commandcode::Translator`]. Resetting the rest is still meaningful for the
/// remaining dialects. Resetting all of them is deliberate: one hop can consult more than one
/// adapter, and a state left behind in *any* of them corrupts the next answer.
pub fn reset_stream_state() {
    commandcode::reset_stream_state();
    google::reset_stream_state();
    responses::reset_stream_state();
    // The two halves of the OpenAI module: pivot→Anthropic and Anthropic→pivot.
    openai::reset_stream_state();
    openai::reset_openai_stream_state();
    anthropic::reset_stream_state();
}

/// The event name the relay emits when it transparently retries a stream with a new model.
///
/// Namespaced so it can never collide with a provider's own event, and so a client that ignores
/// unknown events still terminates the message correctly. See `midstream_policy` in
/// `docs/07-hedged-race.md`.
pub const RETRY_EVENT: &str = "manarouter.retry";

/// Marker emitted inside Freecode `gemini-neon` (Gemini Helium) thought blocks.
const FREECODE_NEON_SUMMARY_MARKER: &str = "[freecode:neon-summary]";

/// Strip every `[freecode:neon-summary]` marker (and immediately trailing inline whitespace /
/// newline) from a thought string. Returns `None` when the marker is absent so the hot path
/// allocates nothing.
fn prune_freecode_neon_summary_text(text: &str) -> Option<String> {
    if !text.contains(FREECODE_NEON_SUMMARY_MARKER) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(FREECODE_NEON_SUMMARY_MARKER) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + FREECODE_NEON_SUMMARY_MARKER.len()..];
        let trimmed = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or_else(|| after.trim_start_matches([' ', '\t']));
        rest = trimmed;
    }
    out.push_str(rest);
    Some(out)
}

fn prune_thinking_field(obj: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    let is_thinking = matches!(
        obj.get("type").and_then(serde_json::Value::as_str),
        Some("thinking" | "thinking_delta")
    );
    if !is_thinking {
        return false;
    }
    let Some(raw) = obj.get("thinking").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(cleaned) = prune_freecode_neon_summary_text(raw) else {
        return false;
    };
    obj.insert("thinking".to_owned(), serde_json::Value::String(cleaned));
    true
}

/// Remove `[freecode:neon-summary]` from non-streaming Freecode Anthropic Messages JSON.
/// Returns `None` when the payload does not contain the marker or is not JSON.
fn prune_freecode_neon_summary_bytes(body: &[u8]) -> Option<Bytes> {
    // Fast byte scan avoids parsing JSON for ordinary responses.
    let raw = std::str::from_utf8(body).ok()?;
    if !raw.contains(FREECODE_NEON_SUMMARY_MARKER) {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let mut changed = false;
    if let Some(content) = value
        .get_mut("content")
        .and_then(serde_json::Value::as_array_mut)
    {
        for block in content {
            if let Some(obj) = block.as_object_mut() {
                changed |= prune_thinking_field(obj);
            }
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

/// Frame one Anthropic SSE JSON payload with its `event:` header (`type` field) so callers
/// forwarding a translated/filtered Anthropic stream keep valid Anthropic SSE framing.
fn anthropic_sse_frame(data: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
        if let Some(kind) = value.get("type").and_then(serde_json::Value::as_str) {
            return sse::named_frame(kind, data);
        }
    }
    sse::data_frame(data)
}

/// Remove `[freecode:neon-summary]` from one Freecode Anthropic SSE JSON payload.
/// Returns `None` when the event was a `thinking_delta` containing only the marker (so callers
/// skip emitting an empty thought chunk).
fn prune_freecode_neon_summary_sse(data: &str) -> Option<String> {
    if !data.contains(FREECODE_NEON_SUMMARY_MARKER) {
        return Some(data.to_owned());
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(data) else {
        return Some(data.to_owned());
    };
    let mut changed = false;
    if let Some(delta) = value
        .get_mut("delta")
        .and_then(serde_json::Value::as_object_mut)
    {
        changed |= prune_thinking_field(delta);
        if changed
            && delta.get("type").and_then(serde_json::Value::as_str) == Some("thinking_delta")
            && delta
                .get("thinking")
                .and_then(serde_json::Value::as_str)
                .is_some_and(str::is_empty)
        {
            return None;
        }
    }
    if let Some(block) = value
        .get_mut("content_block")
        .and_then(serde_json::Value::as_object_mut)
    {
        changed |= prune_thinking_field(block);
    }
    if !changed {
        return Some(data.to_owned());
    }
    serde_json::to_string(&value)
        .ok()
        .or_else(|| Some(data.to_owned()))
}

#[cfg(test)]
mod freecode_tests {
    use super::*;

    #[test]
    fn prunes_neon_summary_marker_from_thinking_text() {
        assert_eq!(prune_freecode_neon_summary_text("plain thought"), None);
        assert_eq!(
            prune_freecode_neon_summary_text("[freecode:neon-summary]\nPlanning the edit.")
                .as_deref(),
            Some("Planning the edit.")
        );
        assert_eq!(
            prune_freecode_neon_summary_text("Before [freecode:neon-summary] after").as_deref(),
            Some("Before after")
        );
        assert_eq!(
            prune_freecode_neon_summary_text("[freecode:neon-summary]").as_deref(),
            Some("")
        );
    }

    #[test]
    fn prunes_neon_summary_from_non_streaming_anthropic_body() {
        let body = serde_json::json!({
            "content": [
                {"type": "thinking", "thinking": "[freecode:neon-summary]\nLet me check."},
                {"type": "text", "text": "Literal [freecode:neon-summary] stays in visible text."}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let pruned = prune_freecode_neon_summary_bytes(&raw).unwrap();
        let out: serde_json::Value = serde_json::from_slice(&pruned).unwrap();
        assert_eq!(out["content"][0]["thinking"], "Let me check.");
        assert_eq!(
            out["content"][1]["text"],
            "Literal [freecode:neon-summary] stays in visible text."
        );
    }

    #[test]
    fn prunes_neon_summary_from_sse_and_drops_empty_thinking_delta() {
        let only_marker = r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"[freecode:neon-summary]\n"}}"#;
        assert_eq!(prune_freecode_neon_summary_sse(only_marker), None);

        let mixed = r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"[freecode:neon-summary] Checking."}}"#;
        let out: serde_json::Value =
            serde_json::from_str(&prune_freecode_neon_summary_sse(mixed).unwrap()).unwrap();
        assert_eq!(out["delta"]["thinking"], "Checking.");

        let text_delta = r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"[freecode:neon-summary]"}}"#;
        assert_eq!(
            prune_freecode_neon_summary_sse(text_delta).as_deref(),
            Some(text_delta)
        );
    }
}
