use std::collections::HashMap;

use bytes::Bytes;
use mr_core::Dialect;
use serde_json::{json, Map, Value};

use crate::openai::{pivot_response_to_anthropic, AnthropicStreamState};
use crate::sse;
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest, SSE_DONE};

pub const COMMAND_CODE_VERSION: &str = "1.82.1";

pub const CLI_ENVIRONMENT: &str = "production";

pub const GENERATE_PATH: &str = "alpha/generate";

pub const DEFAULT_MAX_TOKENS: u64 = 64_000;

pub const DEFAULT_TEMPERATURE: f64 = 0.3;

pub fn from_pivot_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let pivot = crate::openai::to_pivot_request(ctx, body)?;
    let obj = pivot
        .value
        .as_object()
        .ok_or_else(|| TranslateError::MalformedRequest {
            dialect: "openai",
            detail: "request body must be a JSON object".to_string(),
        })?;

    let envelope = build_envelope(ctx, obj);
    let bytes = serde_json::to_vec(&envelope).map_err(|e| TranslateError::MalformedRequest {
        dialect: "openai",
        detail: e.to_string(),
    })?;

    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: true,
        path_override: Some(GENERATE_PATH.to_string()),
    })
}

pub fn build_envelope(ctx: &TranslateCtx<'_>, obj: &Map<String, Value>) -> Value {
    let empty: Vec<Value> = Vec::new();
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut tool_names: HashMap<String, String> = HashMap::new();
    for message in messages {
        for call in tool_calls_of(message) {
            let id = call.get("id").and_then(Value::as_str);
            let name = call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str);
            if let (Some(id), Some(name)) = (id, name) {
                tool_names.insert(id.to_string(), name.to_string());
            }
        }
    }

    let mut system: Vec<String> = Vec::new();
    let mut cc_messages: Vec<Value> = Vec::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");

        if role == "system" || role == "developer" {
            let text = content_to_string(message.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() {
                system.push(text);
            }
            continue;
        }

        if role == "tool" || role == "function" {
            let id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = message
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| tool_names.get(id).cloned())
                .unwrap_or_else(|| "unknown".to_string());
            let value = content_to_string(message.get("content").unwrap_or(&Value::Null));
            let kind = if value.starts_with("Error:") {
                "error-text"
            } else {
                "text"
            };
            cc_messages.push(json!({
                "role": "tool",
                "content": [{
                    "type": "tool-result",
                    "toolCallId": id,
                    "toolName": name,
                    "output": {"type": kind, "value": value},
                }],
            }));
            continue;
        }

        let mut parts: Vec<Value> = Vec::new();
        let text = content_to_string(message.get("content").unwrap_or(&Value::Null));
        if !text.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
        }
        for call in tool_calls_of(message) {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = call.get("function").and_then(|f| f.get("arguments"));
            parts.push(json!({
                "type": "tool-call",
                "toolCallId": id,
                "toolName": name,
                "input": tool_input(args),
            }));
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        cc_messages.push(json!({"role": role, "content": parts}));
    }

    let tools: Vec<Value> = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("function"))
        .filter_map(|t| {
            let function = t.get("function")?;
            let name = function.get("name").and_then(Value::as_str)?;
            let mut tool = Map::new();
            tool.insert("name".into(), json!(name));
            if let Some(description) = function.get("description").and_then(Value::as_str) {
                tool.insert("description".into(), json!(description));
            }
            let schema = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            tool.insert("input_schema".into(), schema);
            Some(Value::Object(tool))
        })
        .collect();

    let max_tokens = obj
        .get("max_completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| obj.get("max_tokens").and_then(Value::as_u64))
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let temperature = obj
        .get("temperature")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_TEMPERATURE);

    json!({
        "config": {
            "workingDir": ".",
            "date": utc_date(mr_core::ids::now_millis()),
            "environment": "cli",
            "structure": [],
            "isGitRepo": false,
            "currentBranch": "",
            "mainBranch": "main",
            "gitStatus": "",
            "recentCommits": [],
        },
        "memory": "",
        "taste": "",
        "skills": "",
        "params": {
            "model": ctx.upstream_model,
            "messages": cc_messages,
            "tools": tools,
            "system": system.join("\n"),
            "max_tokens": max_tokens,
            "temperature": temperature,
            "stream": true,
        },
        "threadId": mr_core::ids::new_id(),
    })
}

fn tool_calls_of(message: &Value) -> &[Value] {
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn content_to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(s) => out.push_str(s),
                    Value::Object(_) => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        } else if let Some(content) = part.get("content").and_then(Value::as_str) {
                            out.push_str(content);
                        } else if let Some(image) = part.get("image_url") {
                            let url = image
                                .as_str()
                                .or_else(|| image.get("url").and_then(Value::as_str))
                                .unwrap_or_default();
                            out.push_str(&image_placeholder(url));
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        other => other.to_string(),
    }
}

fn image_placeholder(url: &str) -> String {
    const MAX_REMOTE_URL_CHARS: usize = 512;
    const MAX_DATA_PREFIX_CHARS: usize = 256;

    if url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        let metadata = url[5..].split(',').next().unwrap_or_default();
        let mut prefix = String::from("data:");
        for ch in metadata.chars().take(MAX_DATA_PREFIX_CHARS) {
            prefix.push(ch);
        }
        if metadata.chars().count() > MAX_DATA_PREFIX_CHARS {
            prefix.push('…');
        }
        return format!("[Image URL: {prefix},…]");
    }

    let mut bounded = url.chars().take(MAX_REMOTE_URL_CHARS).collect::<String>();
    if url.chars().count() > MAX_REMOTE_URL_CHARS {
        bounded.push('…');
    }
    format!("[Image URL: {bounded}]")
}

fn tool_input(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::Object(_)) => arguments.cloned().unwrap_or_else(|| json!({})),
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| json!({"arguments": s}))
        }
        _ => json!({}),
    }
}

fn utc_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Clone)]
pub(crate) struct StreamState {
    id: String,
    model: String,
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
    tool_index: HashMap<String, usize>,
    finish_reason: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    cache_write_tokens_fallback: Option<u64>,
    usage_seen: bool,
    sent_role: bool,
    done: bool,
}

impl StreamState {
    fn new(ctx: &TranslateCtx<'_>) -> Self {
        Self {
            id: new_completion_id(),
            model: ctx.upstream_model.to_string(),
            content: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            tool_index: HashMap::new(),
            finish_reason: "stop".to_string(),
            prompt_tokens: 0,
            completion_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_tokens_fallback: None,
            usage_seen: false,
            sent_role: false,
            done: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Step {
    Text(String),
    Reasoning(String),
    ToolOpen {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
    ToolArgs { index: usize, arguments: String },
    Finish,
    Error(Value),
    Ignored,
}

fn nonempty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn classify(state: &mut StreamState, v: &Value) -> Step {
    if let Some(err) = error_envelope(v) {
        state.done = true;
        return Step::Error(err);
    }

    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text-delta" => {
            let text = v.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return Step::Ignored;
            }
            state.content.push_str(text);
            Step::Text(text.to_string())
        }

        "tool-call" => {
            let id = nonempty_str(v, "toolCallId")
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{}", mr_core::ids::new_id()));
            let arguments = v
                .get("input")
                .map(|input| input.to_string())
                .unwrap_or_else(|| "{}".to_string());
            let name = v
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                return Step::Ignored;
            }
            if state.tool_index.contains_key(&id) {
                return Step::Ignored;
            }
            let index = open_tool_call(state, id.clone(), name.clone(), arguments.clone());
            state.finish_reason = "tool_calls".to_string();
            Step::ToolOpen {
                index,
                id,
                name,
                arguments,
            }
        }

        "tool-use" | "tool-input-start" => {
            let id = nonempty_str(v, "toolCallId")
                .or_else(|| nonempty_str(v, "id"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{}", mr_core::ids::new_id()));
            if state.tool_index.contains_key(&id) {
                return Step::Ignored;
            }
            let name = v
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                return Step::Ignored;
            }
            let index = open_tool_call(state, id.clone(), name.clone(), String::new());
            state.finish_reason = "tool_calls".to_string();
            Step::ToolOpen {
                index,
                id,
                name,
                arguments: String::new(),
            }
        }

        "tool-delta" | "tool-input-delta" => {
            let id = nonempty_str(v, "toolCallId")
                .or_else(|| nonempty_str(v, "id"))
                .unwrap_or("");
            let index = state
                .tool_index
                .get(id)
                .copied()
                .or_else(|| state.tool_calls.len().checked_sub(1));
            let arguments = v
                .get("text")
                .or_else(|| v.get("delta"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(index) = index else {
                return Step::Ignored;
            };
            if arguments.is_empty() {
                return Step::Ignored;
            }
            let Some(call) = state.tool_calls.get_mut(index) else {
                return Step::Ignored;
            };
            call.arguments.push_str(arguments);
            state.finish_reason = "tool_calls".to_string();
            Step::ToolArgs {
                index,
                arguments: arguments.to_string(),
            }
        }

        "finish" => {
            let reason = v.get("finishReason").and_then(Value::as_str).unwrap_or("");
            if reason == "length" || reason == "max_tokens" {
                state.finish_reason = "length".to_string();
            }
            if let Some(usage) = v.get("totalUsage") {
                state.prompt_tokens = usage
                    .get("inputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.completion_tokens = usage
                    .get("outputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let details = usage.get("inputTokenDetails");
                state.cache_read_tokens = details
                    .and_then(|d| d.get("cacheReadTokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.cache_write_tokens = details
                    .and_then(|d| d.get("cacheWriteTokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.usage_seen = true;
            }
            Step::Finish
        }

        "error" => {
            let err = v
                .get("error")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let err = if err.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                v.clone()
            } else {
                err
            };
            state.done = true;
            Step::Error(err)
        }

        "cache-write-tokens" => {
            if let Some(n) = v.get("cacheWriteTokens").and_then(Value::as_u64) {
                state.cache_write_tokens_fallback = Some(n);
            }
            Step::Ignored
        }

        "reasoning-delta" | "reasoning" | "thinking" | "thinking-delta" => {
            let text = v
                .get("text")
                .or_else(|| v.get("delta"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.is_empty() {
                return Step::Ignored;
            }
            state.reasoning.push_str(text);
            Step::Reasoning(text.to_string())
        }

        _ => Step::Ignored,
    }
}

fn open_tool_call(state: &mut StreamState, id: String, name: String, arguments: String) -> usize {
    let index = state.tool_calls.len();
    state.tool_index.insert(id.clone(), index);
    state.tool_calls.push(ToolCall {
        id,
        name,
        arguments,
    });
    index
}

fn new_completion_id() -> String {
    format!("chatcmpl-{}", mr_core::ids::new_id())
}

fn error_envelope(v: &Value) -> Option<Value> {
    let failed = v.get("success").and_then(Value::as_bool) == Some(false);
    if let Some(error) = v.get("error") {
        if failed || v.get("choices").is_none() {
            return Some(error.clone());
        }
    }
    if failed {
        return Some(v.clone());
    }
    None
}

fn error_message(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| "Command Code upstream error".to_string())
}

fn error_to_client(ctx: &TranslateCtx<'_>, error: &Value) -> Value {
    let message = error_message(error);
    if ctx.client_dialect == Dialect::Anthropic {
        return json!({
            "type": "error",
            "error": {"type": "api_error", "message": message},
        });
    }

    let mut err = Map::new();
    err.insert("message".into(), json!(message));
    err.insert("type".into(), json!("api_error"));
    for key in ["code", "status", "docs"] {
        if let Some(value) = error.get(key) {
            if !value.is_null() {
                err.insert(key.into(), value.clone());
            }
        }
    }
    json!({"error": err})
}

pub fn to_pivot_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let text = std::str::from_utf8(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "command-code-go",
        detail: e.to_string(),
    })?;

    let mut state = StreamState::new(ctx);
    let mut error: Option<Value> = None;
    let mut existing: Option<Value> = None;

    for line in text.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .unwrap_or(line.trim())
            .trim();
        if candidate.is_empty() || candidate == SSE_DONE {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        if let Some(err) = error_envelope(&v) {
            error = Some(err);
            break;
        }
        if v.get("type").and_then(Value::as_str).is_some() {
            if let Step::Error(err) = classify(&mut state, &v) {
                error = Some(err);
                break;
            }
            continue;
        }
        if existing.is_none() && v.get("choices").is_some() {
            existing = Some(v);
            continue;
        }
        if let Step::Error(err) = classify(&mut state, &v) {
            error = Some(err);
            break;
        }
    }

    if let Some(err) = error {
        return to_bytes(error_to_client(ctx, &err));
    }

    if let Some(n) = state.cache_write_tokens_fallback {
        if state.cache_write_tokens == 0 {
            state.cache_write_tokens = n;
            state.usage_seen = true;
        }
    }

    let pivot = match existing {
        Some(mut v) => {
            if v.get("id").and_then(Value::as_str).is_none() {
                v["id"] = json!(state.id);
            }
            if v.get("model").and_then(Value::as_str).is_none() {
                v["model"] = json!(state.model);
            }
            v
        }
        None => completion_object(&state),
    };

    let out = match ctx.client_dialect {
        Dialect::Anthropic => pivot_response_to_anthropic(&pivot)?,
        _ => pivot,
    };
    to_bytes(out)
}

fn completion_object(state: &StreamState) -> Value {
    let mut message = if state.tool_calls.is_empty() {
        json!({"role": "assistant", "content": state.content})
    } else {
        let tool_calls: Vec<Value> = state
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": call.arguments},
                })
            })
            .collect();
        let content = if state.content.is_empty() {
            Value::Null
        } else {
            json!(state.content)
        };
        json!({"role": "assistant", "content": content, "tool_calls": tool_calls})
    };
    if !state.reasoning.is_empty() {
        message["reasoning_content"] = json!(state.reasoning);
    }

    json!({
        "id": state.id,
        "object": "chat.completion",
        "created": mr_core::ids::now_millis() / 1000,
        "model": state.model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": state.finish_reason,
        }],
        "usage": {
            "prompt_tokens": state.prompt_tokens,
            "completion_tokens": state.completion_tokens,
            "total_tokens": state.prompt_tokens.saturating_add(state.completion_tokens),
            "prompt_tokens_details": {
                "cached_tokens": state.cache_read_tokens,
            },
            "cache_read_input_tokens": state.cache_read_tokens,
            "cache_write_input_tokens": state.cache_write_tokens,
        },
    })
}

fn to_bytes(value: Value) -> Result<Bytes> {
    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "command-code-go",
            detail: e.to_string(),
        })
}

#[derive(Debug)]
pub struct Translator {
    state: Option<StreamState>,
    anthropic: AnthropicStreamState,
}

impl Default for Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl Translator {
    pub fn new() -> Self {
        Self {
            state: None,
            anthropic: AnthropicStreamState::default(),
        }
    }

    pub fn is_finished(&self) -> bool {
        self.state.as_ref().map(|s| s.done).unwrap_or(false)
    }
}

pub fn translate(
    translator: &mut Translator,
    ctx: &TranslateCtx<'_>,
    data: &str,
) -> Result<Vec<String>> {
    let trimmed = data.trim();
    let candidate = trimmed.strip_prefix("data:").unwrap_or(trimmed).trim();
    if candidate.is_empty() || candidate == SSE_DONE {
        return Ok(Vec::new());
    }
    let Ok(v) = serde_json::from_str::<Value>(candidate) else {
        return Ok(Vec::new());
    };

    let Translator { state, anthropic } = translator;
    if anthropic.message_id.is_empty() {
        *anthropic = AnthropicStreamState::new(ctx.upstream_model);
    }
    let state = state.get_or_insert_with(|| StreamState::new(ctx));
    let step = classify(state, &v);
    let mut out: Vec<String> = Vec::new();
    let mut chunks: Vec<Value> = Vec::new();
    let mut terminate = false;

    match &step {
        Step::Text(text) => {
            let delta = with_role(state, json!({"content": text}));
            chunks.push(chunk(state, delta));
        }

        Step::Reasoning(text) => {
            let delta = with_role(state, json!({"reasoning_content": text}));
            chunks.push(chunk(state, delta));
        }

        Step::ToolOpen {
            index,
            id,
            name,
            arguments,
        } => {
            let delta = with_role(
                state,
                json!({"tool_calls": [{
                    "index": index,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }]}),
            );
            chunks.push(chunk(state, delta));
        }

        Step::ToolArgs { index, arguments } => {
            let delta = with_role(
                state,
                json!({"tool_calls": [{
                    "index": index,
                    "function": {"arguments": arguments},
                }]}),
            );
            chunks.push(chunk(state, delta));
        }

        Step::Finish => {
            if !state.sent_role {
                let delta = with_role(state, json!({}));
                chunks.push(chunk(state, delta));
            }
            if let Some(n) = state.cache_write_tokens_fallback {
                if state.cache_write_tokens == 0 {
                    state.cache_write_tokens = n;
                    state.usage_seen = true;
                }
            }
            state.done = true;
            chunks.push(final_chunk(state));
            terminate = true;
        }

        Step::Error(err) => {
            state.done = true;
            let body = error_to_client(ctx, err);
            match ctx.client_dialect {
                Dialect::Anthropic => out.push(sse::named_frame("error", &body.to_string())),
                _ => {
                    out.push(sse::data_frame(&body.to_string()));
                    out.push(sse::data_frame(SSE_DONE));
                }
            }
        }

        Step::Ignored => {}
    }

    for c in &chunks {
        let body = c.to_string();
        match ctx.client_dialect {
            Dialect::Anthropic => {
                out.extend(crate::openai::translate_chunk_for(anthropic, ctx, &body)?)
            }
            _ => out.push(sse::data_frame(&body)),
        }
    }

    if terminate {
        match ctx.client_dialect {
            Dialect::Anthropic => out.extend(crate::openai::translate_chunk_for(
                anthropic, ctx, SSE_DONE,
            )?),
            _ => out.push(sse::data_frame(SSE_DONE)),
        }
    }

    Ok(out)
}

fn with_role(state: &mut StreamState, mut delta: Value) -> Value {
    if !state.sent_role {
        if let Some(obj) = delta.as_object_mut() {
            obj.insert("role".into(), json!("assistant"));
        }
        state.sent_role = true;
    }
    delta
}

fn chunk(state: &StreamState, delta: Value) -> Value {
    json!({
        "id": state.id,
        "object": "chat.completion.chunk",
        "created": mr_core::ids::now_millis() / 1000,
        "model": state.model,
        "choices": [{"index": 0, "delta": delta}],
    })
}

fn final_chunk(state: &StreamState) -> Value {
    let mut out = json!({
        "id": state.id,
        "object": "chat.completion.chunk",
        "created": mr_core::ids::now_millis() / 1000,
        "model": state.model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": state.finish_reason}],
    });
    if state.usage_seen {
        out["usage"] = json!({
            "prompt_tokens": state.prompt_tokens,
            "completion_tokens": state.completion_tokens,
            "total_tokens": state.prompt_tokens.saturating_add(state.completion_tokens),
            "prompt_tokens_details": {"cached_tokens": state.cache_read_tokens},
            "cache_read_input_tokens": state.cache_read_tokens,
            "cache_write_input_tokens": state.cache_write_tokens,
        });
    }
    out
}
