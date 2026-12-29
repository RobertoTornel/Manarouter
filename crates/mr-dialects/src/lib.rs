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

mod thought;

#[derive(Debug, Clone, Copy)]
pub struct TranslateCtx<'a> {
    pub route: RouteKind,
    pub client_dialect: Dialect,
    pub upstream_dialect: Dialect,
    pub upstream_model: &'a str,
    pub client_streaming: bool,
    pub session_id: Option<&'a str>,
}

impl<'a> TranslateCtx<'a> {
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

    #[inline]
    pub fn is_passthrough(&self) -> bool {
        self.client_dialect.is_passthrough_to(self.upstream_dialect)
    }

    #[inline]
    pub fn upstream_forces_stream(&self) -> bool {
        self.upstream_dialect.force_stream()
    }
}

#[derive(Debug, Clone)]
pub struct TranslatedRequest {
    pub body: Bytes,
    pub content_type: &'static str,
    pub force_stream: bool,
    pub path_override: Option<String>,
}

impl TranslatedRequest {
    pub fn json(body: impl Into<Bytes>) -> Self {
        Self {
            body: body.into(),
            content_type: "application/json",
            force_stream: false,
            path_override: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    #[error("malformed {dialect} request: {detail}")]
    MalformedRequest {
        dialect: &'static str,
        detail: String,
    },

    #[error("malformed {dialect} response: {detail}")]
    MalformedResponse {
        dialect: &'static str,
        detail: String,
    },

    #[error("no translation from {from} to {to} for route {route}")]
    Unsupported {
        from: &'static str,
        to: &'static str,
        route: &'static str,
    },

    #[error("malformed SSE frame: {0}")]
    Sse(String),
}

pub type Result<T, E = TranslateError> = std::result::Result<T, E>;

pub fn translate_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Option<TranslatedRequest>> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        (a, b) if a.is_passthrough_to(b) => Ok(None),

        (
            Dialect::OpenAi,
            Dialect::Copilot | Dialect::ModalVllm | Dialect::Cursor | Dialect::Freebuff,
        )
        | (Dialect::Anthropic, Dialect::Zcode | Dialect::Freecode) => Ok(None),

        (
            Dialect::Anthropic,
            Dialect::OpenAi
            | Dialect::Copilot
            | Dialect::ModalVllm
            | Dialect::Cursor
            | Dialect::Freebuff
            | Dialect::MistralVibeApi,
        ) => openai::from_anthropic_request(ctx, body).map(Some),

        (Dialect::OpenAi, Dialect::Anthropic | Dialect::Zcode | Dialect::Freecode) => {
            anthropic::from_openai_request(ctx, body).map(Some)
        }

        (Dialect::Anthropic, Dialect::ClaudeCli) => {
            claudecli::from_anthropic_request(ctx, body).map(Some)
        }
        (Dialect::OpenAi, Dialect::ClaudeCli) => {
            claudecli::from_openai_request(ctx, body).map(Some)
        }

        (
            Dialect::OpenAi | Dialect::Anthropic,
            Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio,
        ) => google::from_pivot_request(ctx, body).map(Some),

        (Dialect::OpenAi | Dialect::Anthropic, Dialect::CommandCodeGo) => {
            commandcode::from_pivot_request(ctx, body).map(Some)
        }

        (Dialect::OpenAi | Dialect::Anthropic, Dialect::Codex) => {
            responses::from_pivot_request(ctx, body).map(Some)
        }

        (from, to) => Err(TranslateError::Unsupported {
            from: from.as_str(),
            to: to.as_str(),
            route: ctx.route.as_str(),
        }),
    }
}

pub fn translate_response_body(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        (Dialect::OpenAi, Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli) => {
            anthropic::to_openai_response(ctx, body)
        }
        (
            Dialect::Anthropic,
            Dialect::OpenAi
            | Dialect::Copilot
            | Dialect::ModalVllm
            | Dialect::Freebuff
            | Dialect::MistralVibeApi,
        ) => openai::to_anthropic_response(ctx, body),

        (Dialect::OpenAi, Dialect::Copilot | Dialect::ModalVllm | Dialect::Freebuff)
        | (Dialect::Anthropic, Dialect::Zcode | Dialect::ClaudeCli) => {
            Ok(Bytes::copy_from_slice(body))
        }

        (Dialect::OpenAi, Dialect::Cursor) => cursor::to_pivot_response(ctx, body),
        (Dialect::Anthropic, Dialect::Cursor) => cursor::to_anthropic_response(ctx, body),

        (Dialect::Anthropic, Dialect::Freecode) => {
            Ok(prune_freecode_neon_summary_bytes(body)
                .unwrap_or_else(|| Bytes::copy_from_slice(body)))
        }
        (Dialect::OpenAi, Dialect::Freecode) => {
            let pruned = prune_freecode_neon_summary_bytes(body);
            anthropic::to_openai_response(ctx, pruned.as_deref().unwrap_or(body))
        }

        (
            Dialect::OpenAi | Dialect::Anthropic,
            Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio,
        ) => google::to_pivot_response(ctx, body),

        (Dialect::OpenAi | Dialect::Anthropic, Dialect::CommandCodeGo) => {
            commandcode::to_pivot_response(ctx, body)
        }

        (Dialect::OpenAi | Dialect::Anthropic, Dialect::Codex) => {
            responses::to_pivot_response(ctx, body)
        }

        (Dialect::OpenAi, Dialect::OpenAi | Dialect::MistralVibeApi) => {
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

pub fn normalize_openai_content(body: &[u8]) -> Option<Bytes> {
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
        if let Some(usage) = value.get("usage") {
            let existing_cached = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64);
            if existing_cached.is_none() {
                if let Some(cached) = openai::usage_count(usage, openai::OPENAI_CACHE_READ_PATHS) {
                    if let Some(usage_obj) = value.get_mut("usage").and_then(Value::as_object_mut) {
                        let details = usage_obj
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
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

#[derive(Debug, Default)]
pub struct StreamState {
    pub google: google::GoogleStreamState,
    pub anthropic: Option<openai::AnthropicStreamState>,
    pub openai: Option<openai::OpenAiStreamState>,
    pub commandcode: commandcode::Translator,
    pub responses: responses::Translator,
}

impl StreamState {
    pub fn finish(&mut self, ctx: &TranslateCtx<'_>, upstream_failed: bool) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if ctx.upstream_dialect == Dialect::Codex && !ctx.is_passthrough() {
            out.extend(self.responses.finish(ctx));
        }
        if !upstream_failed {
            if let Some(state) = self.anthropic.as_mut() {
                out.extend(openai::sse_to_anthropic_for(ctx, SSE_DONE, state)?);
            }
            if let Some(state) = self.openai.as_mut() {
                out.extend(openai::sse_to_openai_for(
                    ctx,
                    r#"{"type":"message_stop"}"#,
                    state,
                )?);
            }
            if matches!(
                ctx.upstream_dialect,
                Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio
            ) && !ctx.is_passthrough()
            {
                out.extend(google::finish_stream_for(ctx, &mut self.google)?);
            }
        }
        Ok(out)
    }
}

pub fn translate_sse_data_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut StreamState,
) -> Result<Vec<String>> {
    match (ctx.client_dialect, ctx.upstream_dialect) {
        (Dialect::OpenAi, Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli) => {
            let st = state
                .openai
                .get_or_insert_with(|| openai::OpenAiStreamState::new_for(ctx.upstream_model));
            anthropic::sse_to_openai_for(ctx, data, st)
        }
        (
            Dialect::Anthropic,
            Dialect::OpenAi
            | Dialect::Copilot
            | Dialect::ModalVllm
            | Dialect::Cursor
            | Dialect::Freebuff
            | Dialect::MistralVibeApi,
        ) => {
            let st = state
                .anthropic
                .get_or_insert_with(|| openai::AnthropicStreamState::new(ctx.upstream_model));
            openai::sse_to_anthropic_for(ctx, data, st)
        }
        (
            Dialect::OpenAi,
            Dialect::Copilot | Dialect::ModalVllm | Dialect::Cursor | Dialect::Freebuff,
        )
        | (Dialect::Anthropic, Dialect::Zcode | Dialect::ClaudeCli) => Ok(vec![data.to_owned()]),
        (Dialect::Anthropic, Dialect::Freecode) => Ok(prune_freecode_neon_summary_sse(data)
            .map(|cleaned| anthropic_sse_frame(&cleaned))
            .into_iter()
            .collect()),
        (Dialect::OpenAi, Dialect::Freecode) => {
            let Some(cleaned) = prune_freecode_neon_summary_sse(data) else {
                return Ok(Vec::new());
            };
            let st = state
                .openai
                .get_or_insert_with(|| openai::OpenAiStreamState::new_for(ctx.upstream_model));
            anthropic::sse_to_openai_for(ctx, &cleaned, st)
        }
        (Dialect::OpenAi | Dialect::Anthropic, Dialect::CommandCodeGo) => {
            commandcode::translate(&mut state.commandcode, ctx, data)
        }
        (
            Dialect::OpenAi | Dialect::Anthropic,
            Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio,
        ) => google::sse_to_pivot_for(ctx, data, &mut state.google),
        (Dialect::OpenAi | Dialect::Anthropic, Dialect::Codex) => {
            state.responses.translate(ctx, data)
        }
        (Dialect::OpenAi, Dialect::OpenAi | Dialect::MistralVibeApi) => {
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

pub const SSE_DONE: &str = "[DONE]";

pub const RETRY_EVENT: &str = "manarouter.retry";

const FREECODE_NEON_SUMMARY_MARKER: &str = "[freecode:neon-summary]";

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

fn prune_freecode_neon_summary_bytes(body: &[u8]) -> Option<Bytes> {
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

fn anthropic_sse_frame(data: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
        if let Some(kind) = value.get("type").and_then(serde_json::Value::as_str) {
            return sse::named_frame(kind, data);
        }
    }
    sse::data_frame(data)
}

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
