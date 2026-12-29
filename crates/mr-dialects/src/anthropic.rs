use bytes::Bytes;
use serde_json::{json, Map, Value};

use crate::openai::{flatten_text, pivot_wants_stream};
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest};

pub fn from_openai_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let v: Value = serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
        dialect: "openai",
        detail: e.to_string(),
    })?;
    let obj = v
        .as_object()
        .ok_or_else(|| TranslateError::MalformedRequest {
            dialect: "openai",
            detail: "request body must be a JSON object".to_string(),
        })?;

    let stream = pivot_wants_stream(&v);
    let out = pivot_request_to_anthropic(ctx, obj, stream)?;

    let bytes = serde_json::to_vec(&out).map_err(|e| TranslateError::MalformedRequest {
        dialect: "openai",
        detail: e.to_string(),
    })?;

    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: false,
        path_override: Some("messages".to_string()),
    })
}

pub fn pivot_request_to_anthropic(
    ctx: &TranslateCtx<'_>,
    obj: &Map<String, Value>,
    stream: bool,
) -> Result<Value> {
    let mut out = Map::new();
    out.insert("model".into(), json!(ctx.upstream_model));

    let explicit_max_tokens = obj
        .get("max_tokens")
        .or_else(|| obj.get("max_completion_tokens"))
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    let mut max_tokens = explicit_max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);

    if let Some(output_config) = obj.get("output_config").filter(|v| v.is_object()) {
        out.insert("output_config".into(), output_config.clone());
    }
    let mut thinking = obj
        .get("thinking")
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| openai_reasoning_to_anthropic_thinking(obj));
    if let Some(thinking_val) = thinking.as_mut() {
        if let Some(budget) = thinking_val
            .as_object()
            .filter(|t| t.get("type").and_then(Value::as_str) == Some("enabled"))
            .and_then(|t| t.get("budget_tokens"))
            .and_then(Value::as_u64)
        {
            match explicit_max_tokens {
                Some(cap) if cap <= MIN_THINKING_BUDGET => {
                    thinking = None;
                }
                Some(cap) if budget >= cap => {
                    let headroom = THINKING_HEADROOM_TOKENS.min(cap / 2);
                    let fitted = cap
                        .saturating_sub(headroom)
                        .max(MIN_THINKING_BUDGET)
                        .min(cap - 1);
                    if let Some(t) = thinking_val.as_object_mut() {
                        t.insert("budget_tokens".into(), json!(fitted));
                    }
                }
                Some(_) => {}
                None => {
                    max_tokens = max_tokens.max(budget.saturating_add(THINKING_HEADROOM_TOKENS));
                }
            }
        }
    }
    if let Some(thinking_val) = thinking {
        out.insert("thinking".into(), thinking_val);
    }
    out.insert("max_tokens".into(), json!(max_tokens));

    for key in ["temperature", "top_p"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(meta) = obj.get("metadata") {
        out.insert("metadata".into(), meta.clone());
    }
    if let Some(stop) = obj.get("stop") {
        let seqs = match stop {
            Value::String(s) => json!([s]),
            Value::Array(a) => json!(a),
            _ => json!([]),
        };
        if seqs.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            out.insert("stop_sequences".into(), seqs);
        }
    }

    let mut messages: Vec<Value> = Vec::new();
    let mut system_parts: Vec<String> = Vec::new();

    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let t = flatten_text(m.get("content").unwrap_or(&Value::Null));
                if !t.is_empty() {
                    system_parts.push(t);
                }
            }
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.get("tool_call_id").cloned().unwrap_or(json!("")),
                    "content": anthropic_tool_result_content(m.get("content")),
                });
                push_block(&mut messages, "user", block);
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(c) = m.get("content") {
                    let t = flatten_text(c);
                    if !t.is_empty() {
                        blocks.push(json!({"type": "text", "text": t}));
                    }
                }
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let f = c.get("function");
                        let input = f
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": c.get("id").cloned().unwrap_or(json!("")),
                            "name": f.and_then(|f| f.get("name")).cloned().unwrap_or(json!("")),
                            "input": input,
                        }));
                    }
                }
                push_blocks(&mut messages, "assistant", blocks);
            }
            _ => {
                let blocks = user_content_to_blocks(m.get("content"));
                push_blocks(&mut messages, "user", blocks);
            }
        }
    }

    if messages.is_empty() {
        messages.push(json!({"role": "user", "content": [{"type": "text", "text": " "}]}));
    }

    if !system_parts.is_empty() {
        out.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    out.insert("messages".into(), Value::Array(messages));

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools.iter().filter_map(openai_tool_to_anthropic).collect();
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    if let Some(tc) = obj.get("tool_choice").filter(|_| out.contains_key("tools")) {
        if let Some(mapped) = openai_tool_choice_to_anthropic(tc) {
            out.insert("tool_choice".into(), mapped);
        }
    }
    if stream {
        out.insert("stream".into(), json!(true));
    }

    Ok(Value::Object(out))
}

pub const DEFAULT_MAX_TOKENS: u64 = 8192;

const MIN_THINKING_BUDGET: u64 = 1024;

const THINKING_HEADROOM_TOKENS: u64 = 4096;

fn openai_reasoning_to_anthropic_thinking(obj: &Map<String, Value>) -> Option<Value> {
    if let Some(reasoning) = obj.get("reasoning").and_then(Value::as_object) {
        if reasoning.get("enabled").and_then(Value::as_bool) == Some(false) {
            return Some(json!({"type": "disabled"}));
        }
        if let Some(budget) = reasoning
            .get("max_tokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
        {
            return Some(json!({
                "type": "enabled",
                "budget_tokens": budget.max(MIN_THINKING_BUDGET),
            }));
        }
        if let Some(effort) = reasoning.get("effort").and_then(Value::as_str) {
            if let Some(mapped) = effort_to_anthropic_thinking(effort) {
                return Some(mapped);
            }
        }
        if reasoning.get("enabled").and_then(Value::as_bool) == Some(true) {
            return Some(json!({"type": "enabled", "budget_tokens": 10240}));
        }
    }

    obj.get("reasoning_effort")
        .and_then(Value::as_str)
        .and_then(effort_to_anthropic_thinking)
}

fn effort_to_anthropic_thinking(effort: &str) -> Option<Value> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" => Some(json!({"type": "disabled"})),
        "minimal" | "low" => Some(json!({"type": "enabled", "budget_tokens": 1024})),
        "medium" => Some(json!({"type": "enabled", "budget_tokens": 10240})),
        "high" => Some(json!({"type": "enabled", "budget_tokens": 24576})),
        "xhigh" | "ultra" | "max" => Some(json!({"type": "enabled", "budget_tokens": 27904})),
        _ => None,
    }
}

fn user_content_to_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) if s.is_empty() => vec![json!({"type": "text", "text": " "})],
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(parts)) => {
            let mut blocks = Vec::new();
            for p in parts {
                match p.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = p.get("text").filter(|t| t.as_str() != Some("")) {
                            blocks.push(json!({"type": "text", "text": t}));
                        }
                    }
                    Some("image_url") => {
                        if let Some(block) = openai_image_to_anthropic(p) {
                            blocks.push(block);
                        }
                    }
                    _ => {}
                }
            }
            if blocks.is_empty() {
                blocks.push(json!({"type": "text", "text": " "}));
            }
            blocks
        }
        Some(other) => {
            let text = flatten_text(other);
            if text.is_empty() {
                vec![json!({"type": "text", "text": " "})]
            } else {
                vec![json!({"type": "text", "text": text})]
            }
        }
        None => vec![json!({"type": "text", "text": " "})],
    }
}

fn openai_image_to_anthropic(part: &Value) -> Option<Value> {
    let url = part
        .get("image_url")
        .and_then(|i| i.get("url"))
        .and_then(Value::as_str)?;
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        if !meta
            .split(';')
            .skip(1)
            .any(|p| p.trim().eq_ignore_ascii_case("base64"))
        {
            return None;
        }
        let media_type = meta.split(';').next().unwrap_or("image/png");
        if media_type.is_empty() {
            return None;
        }
        Some(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        }))
    } else if url.starts_with("https://") || url.starts_with("http://") {
        Some(json!({
            "type": "image",
            "source": {"type": "url", "url": url}
        }))
    } else {
        None
    }
}

fn openai_tool_to_anthropic(tool: &Value) -> Option<Value> {
    let f = tool.get("function")?;
    Some(json!({
        "name": f.get("name").cloned().unwrap_or(json!("")),
        "description": f.get("description").cloned().unwrap_or(json!("")),
        "input_schema": f
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
    }))
}

fn openai_tool_choice_to_anthropic(tc: &Value) -> Option<Value> {
    match tc {
        Value::String(s) => match s.as_str() {
            "auto" => Some(json!({"type": "auto"})),
            "required" | "any" => Some(json!({"type": "any"})),
            "none" => Some(json!({"type": "none"})),
            _ => Some(json!({"type": "auto"})),
        },
        Value::Object(o) => {
            let name = o
                .get("function")
                .and_then(|f| f.get("name"))
                .cloned()
                .unwrap_or(json!(""));
            Some(json!({"type": "tool", "name": name}))
        }
        _ => Some(json!({"type": "auto"})),
    }
}

fn anthropic_tool_result_content(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(s)) => json!(s),
        Some(Value::Array(parts)) => {
            let blocks: Vec<Value> = parts
                .iter()
                .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                    Some("text") => p.get("text").map(|t| json!({"type": "text", "text": t})),
                    Some("image_url") => openai_image_to_anthropic(p),
                    _ => None,
                })
                .collect();
            if blocks.is_empty() {
                json!("")
            } else {
                Value::Array(blocks)
            }
        }
        Some(other) => json!(flatten_text(other)),
        None => json!(""),
    }
}

fn push_block(messages: &mut Vec<Value>, role: &str, block: Value) {
    push_blocks(messages, role, vec![block]);
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                arr.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({"role": role, "content": Value::Array(blocks)}));
}

pub fn to_openai_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    crate::openai::to_openai_response(ctx, body)
}

pub fn sse_to_openai_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut crate::openai::OpenAiStreamState,
) -> Result<Vec<String>> {
    crate::openai::sse_to_openai_for(ctx, data, state)
}

pub use crate::openai::map_anthropic_stop_reason as map_stop_reason;
