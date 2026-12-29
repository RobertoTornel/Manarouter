use bytes::Bytes;
use serde_json::{json, Map, Value};

use crate::sse;
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest};

#[derive(Debug, Clone)]
pub struct PivotRequest {
    pub value: Value,
    pub stream: bool,
}

impl PivotRequest {
    pub fn model(&self) -> Option<&str> {
        self.value.get("model").and_then(Value::as_str)
    }

    pub fn messages(&self) -> &[Value] {
        self.value
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn tools(&self) -> &[Value] {
        self.value
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

pub fn to_pivot_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<PivotRequest> {
    let value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: ctx.client_dialect.as_str(),
            detail: e.to_string(),
        })?;
    let obj = value
        .as_object()
        .ok_or_else(|| TranslateError::MalformedRequest {
            dialect: ctx.client_dialect.as_str(),
            detail: "request body must be a JSON object".to_string(),
        })?;

    match ctx.client_dialect {
        mr_core::Dialect::Anthropic => anthropic_request_into_pivot(ctx, obj),
        _ => Ok(PivotRequest {
            stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
            value,
        }),
    }
}

fn carry_routing(obj: &Map<String, Value>, primary: &str, out: &mut Map<String, Value>) {
    for key in ["provider", "plugins"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(models) = obj.get("models") {
        out.insert("models".into(), models.clone());
        return;
    }
    let Some(fallbacks) = obj.get("fallbacks").and_then(Value::as_array) else {
        return;
    };
    let mut models = Vec::with_capacity(fallbacks.len() + 1);
    models.push(Value::String(primary.to_owned()));
    models.extend(fallbacks.iter().filter_map(|entry| {
        entry
            .as_str()
            .or_else(|| entry.get("model").and_then(Value::as_str))
            .map(|model| Value::String(model.to_owned()))
    }));
    if models.len() > 1 {
        out.insert("models".into(), Value::Array(models));
    }
}

pub fn anthropic_request_into_pivot(
    ctx: &TranslateCtx<'_>,
    obj: &Map<String, Value>,
) -> Result<PivotRequest> {
    let mut out = Map::new();
    out.insert("model".into(), json!(ctx.upstream_model));

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    for key in ["max_tokens", "temperature", "top_p", "metadata"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(stops) = obj.get("stop_sequences") {
        out.insert("stop".into(), stops.clone());
    }
    if let Some(effort) = anthropic_thinking_to_reasoning_effort(obj) {
        out.insert("reasoning_effort".into(), json!(effort));
    }
    carry_routing(obj, ctx.upstream_model, &mut out);

    let mut messages: Vec<Value> = Vec::new();

    if let Some(system) = obj.get("system") {
        let text = flatten_text(system);
        if !text.is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }

    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match m.get("content") {
            Some(Value::String(s)) => {
                messages.push(json!({"role": role, "content": s}));
            }
            Some(Value::Array(blocks)) => {
                let (content, tool_calls, tool_results) = split_blocks(blocks);
                if !tool_results.is_empty() {
                    for tr in tool_results {
                        messages.push(tr);
                    }
                }
                if content.is_some() || !tool_calls.is_empty() {
                    let mut msg = Map::new();
                    msg.insert("role".into(), json!(role));
                    match content {
                        Some(c) => {
                            msg.insert("content".into(), c);
                        }
                        None => {
                            msg.insert("content".into(), Value::Null);
                        }
                    }
                    if !tool_calls.is_empty() {
                        msg.insert("tool_calls".into(), Value::Array(tool_calls));
                    }
                    messages.push(Value::Object(msg));
                }
            }
            _ => {
                messages.push(json!({"role": role, "content": ""}));
            }
        }
    }
    out.insert("messages".into(), Value::Array(messages));

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools.iter().map(anthropic_tool_to_openai).collect();
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    if let Some(tc) = obj.get("tool_choice") {
        out.insert("tool_choice".into(), anthropic_tool_choice_to_openai(tc));
    }
    if stream {
        out.insert("stream".into(), json!(true));
    }

    Ok(PivotRequest {
        value: Value::Object(out),
        stream,
    })
}

fn anthropic_thinking_to_reasoning_effort(obj: &Map<String, Value>) -> Option<&'static str> {
    let thinking = obj.get("thinking").and_then(Value::as_object);
    let thinking_type = thinking
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str);
    if thinking_type == Some("disabled") {
        return Some("none");
    }
    if let Some(effort) = obj
        .get("output_config")
        .and_then(Value::as_object)
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
    {
        return match effort.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "disabled" => Some("none"),
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" | "ultra" | "max" => Some("xhigh"),
            _ => None,
        };
    }
    match thinking_type {
        Some("adaptive") => Some("high"),
        Some("enabled") => {
            let budget = thinking
                .and_then(|t| t.get("budget_tokens"))
                .and_then(Value::as_u64);
            Some(match budget {
                Some(b) if b <= 2048 => "low",
                Some(b) if b <= 16384 => "medium",
                Some(_) => "high",
                None => "medium",
            })
        }
        _ => None,
    }
}

fn anthropic_tool_to_openai(tool: &Value) -> Value {
    let name = tool.get("name").cloned().unwrap_or(json!(""));
    let description = tool.get("description").cloned().unwrap_or(json!(""));
    let parameters = tool
        .get("input_schema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({
        "type": "function",
        "function": {"name": name, "description": description, "parameters": parameters}
    })
}

fn anthropic_tool_choice_to_openai(tc: &Value) -> Value {
    match tc.get("type").and_then(Value::as_str) {
        Some("auto") => json!("auto"),
        Some("any") => json!("required"),
        Some("none") => json!("none"),
        Some("tool") => json!({
            "type": "function",
            "function": {"name": tc.get("name").cloned().unwrap_or(json!(""))}
        }),
        _ => json!("auto"),
    }
}

fn split_blocks(blocks: &[Value]) -> (Option<Value>, Vec<Value>, Vec<Value>) {
    let mut content_parts: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();

    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = b.get("text") {
                    content_parts.push(json!({"type": "text", "text": t}));
                }
            }
            Some("image") => {
                if let Some(url) = anthropic_image_to_data_url(b) {
                    content_parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
                }
            }
            Some("tool_use") => {
                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": b.get("id").cloned().unwrap_or(json!("")),
                    "type": "function",
                    "function": {
                        "name": b.get("name").cloned().unwrap_or(json!("")),
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    }
                }));
            }
            Some("tool_result") => {
                let text = flatten_text(b.get("content").unwrap_or(&Value::Null));
                let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let body = if is_error {
                    format!("Error: {text}")
                } else {
                    text
                };
                tool_results.push(json!({
                    "role": "tool",
                    "tool_call_id": b.get("tool_use_id").cloned().unwrap_or(json!("")),
                    "content": body,
                }));
            }
            Some("thinking") | Some("redacted_thinking") => {
            }
            _ => {
            }
        }
    }

    let content = if content_parts.is_empty() {
        None
    } else if content_parts.len() == 1 && content_parts[0].get("type") == Some(&json!("text")) {
        content_parts[0].get("text").cloned()
    } else {
        Some(Value::Array(content_parts))
    };

    (content, tool_calls, tool_results)
}

fn anthropic_image_to_data_url(block: &Value) -> Option<String> {
    let source = block.get("source")?;
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            Some(format!("data:{media};base64,{data}"))
        }
        Some("url") => source.get("url").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

pub fn flatten_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut out = String::new();
            for b in blocks {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn rewrite_model(v: &mut Value, model: &str) {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("model".into(), json!(model));
    }
}

pub fn pivot_wants_stream(v: &Value) -> bool {
    v.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

pub fn from_anthropic_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let pivot = to_pivot_request(ctx, body)?;
    let bytes = serde_json::to_vec(&pivot.value).map_err(|e| TranslateError::MalformedRequest {
        dialect: "anthropic",
        detail: e.to_string(),
    })?;
    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: false,
        path_override: Some("chat/completions".to_string()),
    })
}

pub fn to_anthropic_response(_ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let v: Value = serde_json::from_slice(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "openai",
        detail: e.to_string(),
    })?;
    let out = pivot_response_to_anthropic(&v)?;
    serde_json::to_vec(&out)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "openai",
            detail: e.to_string(),
        })
}

pub fn pivot_response_to_anthropic(v: &Value) -> Result<Value> {
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());

    let message = choice.and_then(|c| c.get("message"));
    let mut content: Vec<Value> = Vec::new();

    if let Some(rc) = message
        .and_then(|m| {
            m.get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    m.get("reasoning")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
        })
    {
        content.push(json!({"type": "thinking", "thinking": rc}));
    }

    if let Some(text) = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
    {
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
    } else if let Some(parts) = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        let mut text = String::new();
        for part in parts {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                text.push_str(t);
            }
        }
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
    }

    if let Some(calls) = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for c in calls {
            let f = c.get("function");
            let input = f
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| json!({}));
            content.push(json!({
                "type": "tool_use",
                "id": c.get("id").cloned().unwrap_or(json!("")),
                "name": f.and_then(|f| f.get("name")).cloned().unwrap_or(json!("")),
                "input": input,
            }));
        }
    }

    let mut stop_reason = map_finish_reason(
        choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str),
    );
    if stop_reason == json!("end_turn")
        && content
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
    {
        stop_reason = json!("tool_use");
    }

    let usage = v.get("usage");
    let (input_tokens, output_tokens, cache_read, cache_write) =
        openai_usage_to_anthropic_parts(usage);
    let mut usage_out = json!({"input_tokens": input_tokens, "output_tokens": output_tokens});
    if cache_read > 0 {
        usage_out["cache_read_input_tokens"] = json!(cache_read);
    }
    if cache_write > 0 {
        usage_out["cache_creation_input_tokens"] = json!(cache_write);
    }

    Ok(json!({
        "id": v.get("id").cloned().unwrap_or_else(|| json!(format!("msg_{}", mr_core::ids::new_id()))),
        "type": "message",
        "role": "assistant",
        "model": v.get("model").cloned().unwrap_or(json!("")),
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": usage_out,
    }))
}

pub fn map_finish_reason(reason: Option<&str>) -> Value {
    match reason {
        Some("length") => json!("max_tokens"),
        Some("tool_calls") | Some("function_call") => json!("tool_use"),
        Some("stop") | None => json!("end_turn"),
        Some("content_filter") => json!("refusal"),
        Some(_) => Value::Null,
    }
}

#[derive(Debug, Default, Clone)]
pub struct AnthropicStreamState {
    pub terminated: bool,
    pub started: bool,
    pub open_block: Option<usize>,
    pub open_block_type: Option<String>,
    pub next_index: usize,
    pending_tools: Vec<PendingTool>,
    tool_indices: std::collections::HashMap<u64, usize>,
    tool_by_id: std::collections::HashMap<String, usize>,
    pending_tool_bytes: usize,
    finish_reason: Option<String>,
    output_tokens: u64,
    pub model: String,
    pub message_id: String,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub emitted_tool_calls: bool,
}

#[derive(Debug, Default, Clone)]
struct PendingTool {
    id: String,
    name: String,
    arguments: String,
}

impl AnthropicStreamState {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            message_id: format!("msg_{}", mr_core::ids::new_id()),
            ..Self::default()
        }
    }
}

pub fn sse_to_anthropic_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut AnthropicStreamState,
) -> Result<Vec<String>> {
    translate_chunk(ctx, data, state)
}

pub(crate) fn translate_chunk_for(
    state: &mut AnthropicStreamState,
    ctx: &TranslateCtx<'_>,
    data: &str,
) -> Result<Vec<String>> {
    translate_chunk(ctx, data, state)
}

fn translate_chunk(
    _ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut AnthropicStreamState,
) -> Result<Vec<String>> {
    if state.terminated {
        return Ok(Vec::new());
    }
    if data.trim() == "[DONE]" {
        state.terminated = true;
        let mut out = Vec::new();
        if let Some(idx) = state.open_block.take() {
            out.push(sse::named_frame(
                "content_block_stop",
                &json!({"type":"content_block_stop", "index":idx}).to_string(),
            ));
        }
        for tool in &state.pending_tools {
            let idx = state.next_index;
            state.next_index += 1;
            out.push(sse::named_frame("content_block_start", &json!({"type":"content_block_start", "index":idx, "content_block":{"type":"tool_use", "id":tool.id, "name":tool.name, "input":{}}}).to_string()));
            if !tool.arguments.is_empty() {
                out.push(sse::named_frame("content_block_delta", &json!({"type":"content_block_delta", "index":idx, "delta":{"type":"input_json_delta", "partial_json":tool.arguments}}).to_string()));
            }
            out.push(sse::named_frame(
                "content_block_stop",
                &json!({"type":"content_block_stop", "index":idx}).to_string(),
            ));
        }
        let reason = match state.finish_reason.as_deref() {
            Some("stop") | None if state.emitted_tool_calls => json!("tool_use"),
            reason => map_finish_reason(reason),
        };
        let cached_total = state
            .cache_read_tokens
            .saturating_add(state.cache_write_tokens)
            .min(state.input_tokens);
        let uncached_input = state.input_tokens - cached_total;
        let mut usage_out = json!({
            "input_tokens": uncached_input,
            "output_tokens": state.output_tokens,
        });
        if state.cache_read_tokens > 0 {
            usage_out["cache_read_input_tokens"] =
                json!(state.cache_read_tokens.min(state.input_tokens));
        }
        if state.cache_write_tokens > 0 {
            usage_out["cache_creation_input_tokens"] = json!(state.cache_write_tokens);
        }
        out.push(sse::named_frame("message_delta", &json!({"type":"message_delta", "delta":{"stop_reason":reason, "stop_sequence":Value::Null}, "usage":usage_out}).to_string()));
        out.push(sse::named_frame(
            "message_stop",
            &json!({"type": "message_stop"}).to_string(),
        ));
        return Ok(out);
    }

    let chunk: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => return Ok(Vec::new()),
    };

    if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
        state.terminated = true;
        state.pending_tools.clear();
        return Ok(vec![sse::named_frame(
            "error",
            &json!({"type":"error", "error":error}).to_string(),
        )]);
    }

    let mut out = Vec::new();
    if !state.started {
        state.started = true;
        out.push(sse::named_frame(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": state.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": state.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}
                }
            })
            .to_string(),
        ));
    }

    if let Some(u) = chunk.get("usage") {
        if let Some(p) = usage_count(u, &[&["prompt_tokens"], &["input_tokens"]]) {
            state.input_tokens = state.input_tokens.max(p);
        }
        if let Some(c) = usage_count(u, OPENAI_CACHE_READ_PATHS) {
            state.cache_read_tokens = state.cache_read_tokens.max(c);
        }
        if let Some(w) = usage_count(u, OPENAI_CACHE_WRITE_PATHS) {
            state.cache_write_tokens = state.cache_write_tokens.max(w);
        }
    }

    let delta = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("delta"));

    if let Some(rc) = delta.and_then(|d| {
        d.get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                d.get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
    }) {
        if state.open_block_type.as_deref() != Some("thinking") {
            if let Some(idx) = state.open_block.take() {
                out.push(sse::named_frame(
                    "content_block_stop",
                    &json!({"type": "content_block_stop", "index": idx}).to_string(),
                ));
            }
            let i = state.next_index;
            state.next_index += 1;
            state.open_block = Some(i);
            state.open_block_type = Some("thinking".into());
            out.push(sse::named_frame(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": i,
                    "content_block": {"type": "thinking", "thinking": ""}
                })
                .to_string(),
            ));
        }
        out.push(sse::named_frame(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": state.open_block.unwrap_or(0),
                "delta": {"type": "thinking_delta", "thinking": rc}
            })
            .to_string(),
        ));
    }

    if let Some(text) = delta.and_then(|d| d.get("content")).and_then(Value::as_str) {
        if !text.is_empty() {
            if state.open_block_type.as_deref() != Some("text") {
                if let Some(idx) = state.open_block.take() {
                    out.push(sse::named_frame(
                        "content_block_stop",
                        &json!({"type": "content_block_stop", "index": idx}).to_string(),
                    ));
                }
                let i = state.next_index;
                state.next_index += 1;
                state.open_block = Some(i);
                state.open_block_type = Some("text".into());
                out.push(sse::named_frame(
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": i,
                        "content_block": {"type": "text", "text": ""}
                    })
                    .to_string(),
                ));
            }
            out.push(sse::named_frame(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": state.open_block.unwrap_or(0),
                    "delta": {"type": "text_delta", "text": text}
                })
                .to_string(),
            ));
        }
    }

    if let Some(u) = chunk
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(Value::as_u64)
    {
        state.output_tokens = u;
    }
    if let Some(calls) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for c in calls {
            let index = c.get("index").and_then(Value::as_u64).unwrap_or(0);
            let id = c
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let function = c.get("function");
            let name = function
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = function
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let added = id
                .map_or(0, str::len)
                .saturating_add(name.len())
                .saturating_add(args.len());
            if state.pending_tool_bytes.saturating_add(added) > 1024 * 1024
                || state.pending_tools.len() >= 4096
                    && id.is_some_and(|id| !state.tool_by_id.contains_key(id))
            {
                state.terminated = true;
                state.pending_tools.clear();
                out.push(sse::named_frame("error", &json!({"type":"error", "error":{"type":"api_error", "message":"Upstream tool calls exceeded the stream buffer limit"}}).to_string()));
                return Ok(out);
            }
            state.pending_tool_bytes += added;
            let existing = match id {
                Some(id) => state.tool_by_id.get(id).copied().or_else(|| {
                    state
                        .tool_indices
                        .get(&index)
                        .copied()
                        .filter(|&i| state.pending_tools[i].id.is_empty())
                }),
                None => state.tool_indices.get(&index).copied(),
            };
            let i = existing.unwrap_or_else(|| {
                state.pending_tools.push(PendingTool::default());
                state.pending_tools.len() - 1
            });
            if state.pending_tools.len() > 4096 {
                state.terminated = true;
                state.pending_tools.clear();
                out.push(sse::named_frame("error", &json!({"type":"error", "error":{"type":"api_error", "message":"Upstream tool calls exceeded the stream buffer limit"}}).to_string()));
                return Ok(out);
            }
            state.tool_indices.insert(index, i);
            if let Some(id) = id {
                state.tool_by_id.insert(id.to_owned(), i);
                state.pending_tools[i].id = id.to_owned();
            }
            state.pending_tools[i].name.push_str(name);
            state.pending_tools[i].arguments.push_str(args);
            state.emitted_tool_calls = true;
        }
    }
    if let Some(fr) = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .filter(|fr| !fr.is_empty())
    {
        state.finish_reason = Some(fr.to_owned());
    }

    Ok(out)
}

pub fn to_openai_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let v: Value = serde_json::from_slice(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "anthropic",
        detail: e.to_string(),
    })?;
    let out = anthropic_response_to_pivot(ctx, &v)?;
    serde_json::to_vec(&out)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "anthropic",
            detail: e.to_string(),
        })
}

pub fn anthropic_response_to_pivot(ctx: &TranslateCtx<'_>, v: &Value) -> Result<Value> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    for block in v
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
            Some("thinking") => {
                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                    reasoning.push_str(t);
                }
            }
            Some("tool_use") => {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": block.get("id").cloned().unwrap_or(json!("")),
                    "type": "function",
                    "function": {
                        "name": block.get("name").cloned().unwrap_or(json!("")),
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    }
                }));
            }
            _ => {}
        }
    }

    let usage = anthropic_usage_to_openai(v.get("usage"));

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if text.is_empty() && !tool_calls.is_empty() {
        message.insert("content".into(), Value::Null);
    } else {
        message.insert("content".into(), json!(text));
    }
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(reasoning));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }

    Ok(json!({
        "id": v.get("id").cloned().unwrap_or_else(|| json!(format!("chatcmpl-{}", mr_core::ids::new_id()))),
        "object": "chat.completion",
        "created": mr_core::ids::now_millis() / 1000,
        "model": ctx.upstream_model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": map_anthropic_stop_reason(
                v.get("stop_reason").and_then(Value::as_str)
            ),
        }],
        "usage": usage,
    }))
}

pub(crate) const OPENAI_CACHE_READ_PATHS: &[&[&str]] = &[
    &["prompt_tokens_details", "cached_tokens"],
    &["prompt_tokens_details", "cache_read_tokens"],
    &["prompt_tokens_details", "cached_prompt_tokens"],
    &["input_tokens_details", "cached_tokens"],
    &["input_tokens_details", "cache_read_tokens"],
    &["prompt_cache_hit_tokens"],
    &["prompt_cache_read_tokens"],
    &["cache_read_input_tokens"],
    &["cacheReadInputTokens"],
    &["cache_read_tokens"],
    &["cached_tokens"],
];

const OPENAI_CACHE_WRITE_PATHS: &[&[&str]] = &[
    &["prompt_tokens_details", "cache_write_tokens"],
    &["prompt_tokens_details", "cache_creation_tokens"],
    &["input_tokens_details", "cache_write_tokens"],
    &["input_tokens_details", "cache_creation_tokens"],
    &["cache_creation_input_tokens"],
    &["cacheCreationInputTokens"],
    &["cache_write_tokens"],
    &["cache_creation_tokens"],
];

fn value_as_u64(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(f) = value.as_f64() {
        if f.is_finite() && f >= 0.0 && f.round() < u64::MAX as f64 {
            return Some(f.round() as u64);
        }
    }
    value.as_str().and_then(|s| s.trim().parse::<u64>().ok())
}

pub(crate) fn usage_count(usage: &Value, paths: &[&[&str]]) -> Option<u64> {
    for path in paths {
        let mut cursor = usage;
        let mut found = true;
        for key in *path {
            match cursor.get(*key) {
                Some(next) => cursor = next,
                None => {
                    found = false;
                    break;
                }
            }
        }
        if found {
            if let Some(n) = value_as_u64(cursor) {
                return Some(n);
            }
        }
    }
    None
}

fn openai_usage_to_anthropic_parts(usage: Option<&Value>) -> (u64, u64, u64, u64) {
    let Some(u) = usage else {
        return (0, 0, 0, 0);
    };
    let prompt_tokens = usage_count(u, &[&["prompt_tokens"], &["input_tokens"]]).unwrap_or(0);
    let output_tokens = usage_count(u, &[&["completion_tokens"], &["output_tokens"]]).unwrap_or(0);
    let cache_read = usage_count(u, OPENAI_CACHE_READ_PATHS).unwrap_or(0);
    let cache_write = usage_count(u, OPENAI_CACHE_WRITE_PATHS).unwrap_or(0);
    let cached_total = cache_read.saturating_add(cache_write).min(prompt_tokens);
    let input_tokens = prompt_tokens - cached_total;
    (
        input_tokens,
        output_tokens,
        cache_read.min(prompt_tokens),
        cache_write,
    )
}

fn anthropic_usage_to_openai(usage: Option<&Value>) -> Value {
    let uncached = usage
        .and_then(|u| usage_count(u, &[&["input_tokens"], &["prompt_tokens"]]))
        .unwrap_or(0);
    let output = usage
        .and_then(|u| usage_count(u, &[&["output_tokens"], &["completion_tokens"]]))
        .unwrap_or(0);
    let cached = usage
        .and_then(|u| usage_count(u, OPENAI_CACHE_READ_PATHS))
        .unwrap_or(0);
    let cache_write = usage
        .and_then(|u| usage_count(u, OPENAI_CACHE_WRITE_PATHS))
        .unwrap_or(0);
    let prompt = uncached.saturating_add(cached).saturating_add(cache_write);
    let mut details = json!({ "cached_tokens": cached });
    if cache_write > 0 {
        details["cache_write_tokens"] = json!(cache_write);
    }
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": output,
        "total_tokens": prompt.saturating_add(output),
        "prompt_tokens_details": details,
    })
}

pub fn map_anthropic_stop_reason(reason: Option<&str>) -> Value {
    match reason {
        Some("end_turn") | Some("stop_sequence") => json!("stop"),
        Some("max_tokens") => json!("length"),
        Some("tool_use") => json!("tool_calls"),
        Some("refusal") => json!("content_filter"),
        None => json!("stop"),
        Some(_) => json!("stop"),
    }
}

#[derive(Debug, Default)]
pub struct OpenAiStreamState {
    pub terminated: bool,
    pub id: String,
    pub role_sent: bool,
    pub next_tool_index: u64,
    pub tool_indices: std::collections::HashMap<u64, u64>,
    pub model: String,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub usage_seen: bool,
}

impl OpenAiStreamState {
    pub fn new_for(model: impl Into<String>) -> Self {
        Self {
            id: format!("chatcmpl-{}", mr_core::ids::new_id()),
            model: model.into(),
            ..Default::default()
        }
    }

    fn record_anthropic_usage(&mut self, usage: &Value) {
        self.usage_seen = true;
        if let Some(v) = usage_count(usage, &[&["input_tokens"], &["prompt_tokens"]]) {
            self.input_tokens = self.input_tokens.max(v);
        }
        if let Some(v) = usage_count(usage, OPENAI_CACHE_READ_PATHS) {
            self.cache_read_tokens = self.cache_read_tokens.max(v);
        }
        if let Some(v) = usage_count(usage, OPENAI_CACHE_WRITE_PATHS) {
            self.cache_write_tokens = self.cache_write_tokens.max(v);
        }
        if let Some(v) = usage_count(usage, &[&["output_tokens"], &["completion_tokens"]]) {
            self.output_tokens = self.output_tokens.max(v);
        }
    }

    fn has_usage_counts(&self) -> bool {
        self.input_tokens != 0
            || self.cache_read_tokens != 0
            || self.cache_write_tokens != 0
            || self.output_tokens != 0
    }

    fn openai_usage(&self) -> Option<Value> {
        if !self.usage_seen {
            return None;
        }
        let prompt = self
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        let mut details = json!({ "cached_tokens": self.cache_read_tokens });
        if self.cache_write_tokens > 0 {
            details["cache_write_tokens"] = json!(self.cache_write_tokens);
        }
        Some(json!({
            "prompt_tokens": prompt,
            "completion_tokens": self.output_tokens,
            "total_tokens": prompt.saturating_add(self.output_tokens),
            "prompt_tokens_details": details,
        }))
    }
}

pub fn sse_to_openai_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut OpenAiStreamState,
) -> Result<Vec<String>> {
    sse_to_openai_chunk(ctx, data, state)
}

fn sse_to_openai_chunk(
    _ctx: &TranslateCtx<'_>,
    data: &str,
    st: &mut OpenAiStreamState,
) -> Result<Vec<String>> {
    if st.terminated {
        return Ok(Vec::new());
    }

    let chunk: Value = match serde_json::from_str(data) {
        Ok(v) => v,

        Err(_) => return Ok(Vec::new()),
    };

    let kind = chunk.get("type").and_then(Value::as_str).unwrap_or("");

    let mut out = Vec::new();

    if !st.role_sent && kind != "message_stop" {
        st.role_sent = true;

        out.push(sse::data_frame(
            &json!({

                "id": st.id, "object": "chat.completion.chunk",

                "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""},

                             "finish_reason": Value::Null}]

            })
            .to_string(),
        ));
    }

    if kind == "message_start" {
        if let Some(u) = chunk.get("message").and_then(|m| m.get("usage")) {
            st.record_anthropic_usage(u);
        }
    }

    match kind {
        "content_block_delta" => {
            let d = chunk.get("delta").cloned().unwrap_or(Value::Null);

            match d.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(t) = d.get("text").and_then(Value::as_str) {
                        out.push(sse::data_frame(
                            &json!({

                                "id": st.id, "object": "chat.completion.chunk",

                                "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                                "choices": [{"index": 0, "delta": {"content": t},

                                             "finish_reason": Value::Null}]

                            })
                            .to_string(),
                        ));
                    }
                }

                Some("thinking_delta") => {
                    if let Some(t) = d.get("thinking").and_then(Value::as_str) {
                        out.push(sse::data_frame(
                            &json!({

                                "id": st.id, "object": "chat.completion.chunk",

                                "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                                "choices": [{"index": 0,

                                             "delta": {"reasoning_content": t},

                                             "finish_reason": Value::Null}]

                            })
                            .to_string(),
                        ));
                    }
                }

                Some("input_json_delta") => {
                    let block = chunk.get("index").and_then(Value::as_u64).unwrap_or(0);

                    let ti = *st.tool_indices.entry(block).or_insert_with(|| {
                        let i = st.next_tool_index;

                        st.next_tool_index += 1;

                        i
                    });

                    if let Some(p) = d.get("partial_json").and_then(Value::as_str) {
                        out.push(sse::data_frame(
                            &json!({

                                "id": st.id, "object": "chat.completion.chunk",

                                "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                                "choices": [{"index": 0, "delta": {"tool_calls": [{

                                    "index": ti, "function": {"arguments": p}

                                }]}, "finish_reason": Value::Null}]

                            })
                            .to_string(),
                        ));
                    }
                }

                _ => {}
            }
        }

        "content_block_start" => {
            let cb = chunk.get("content_block").cloned().unwrap_or(Value::Null);

            match cb.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let block = chunk.get("index").and_then(Value::as_u64).unwrap_or(0);

                    let ti = *st.tool_indices.entry(block).or_insert_with(|| {
                        let i = st.next_tool_index;

                        st.next_tool_index += 1;

                        i
                    });

                    out.push(sse::data_frame(
                        &json!({

                            "id": st.id, "object": "chat.completion.chunk",

                            "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                            "choices": [{"index": 0, "delta": {"tool_calls": [{

                                "index": ti,

                                "id": cb.get("id").cloned().unwrap_or(json!("")),

                                "type": "function",

                                "function": {"name": cb.get("name").cloned().unwrap_or(json!("")),

                                             "arguments": ""}

                            }]}, "finish_reason": Value::Null}]

                        })
                        .to_string(),
                    ));
                }
                Some("thinking") => {
                    if let Some(t) = cb
                        .get("thinking")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(sse::data_frame(
                            &json!({
                                "id": st.id, "object": "chat.completion.chunk",
                                "created": mr_core::ids::now_millis() / 1000, "model": st.model,
                                "choices": [{"index": 0,
                                             "delta": {"reasoning_content": t},
                                             "finish_reason": Value::Null}]
                            })
                            .to_string(),
                        ));
                    }
                }
                Some("text") => {
                    if let Some(t) = cb
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(sse::data_frame(
                            &json!({
                                "id": st.id, "object": "chat.completion.chunk",
                                "created": mr_core::ids::now_millis() / 1000, "model": st.model,
                                "choices": [{"index": 0,
                                             "delta": {"content": t},
                                             "finish_reason": Value::Null}]
                            })
                            .to_string(),
                        ));
                    }
                }
                _ => {}
            }
        }

        "message_delta" => {
            let sr = chunk
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str);

            let reported_output = chunk
                .get("usage")
                .is_some_and(|u| u.get("output_tokens").is_some());
            if let Some(u) = chunk.get("usage") {
                st.record_anthropic_usage(u);
            }

            let mut v = json!({

                "id": st.id, "object": "chat.completion.chunk",

                "created": mr_core::ids::now_millis() / 1000, "model": st.model,

                "choices": [{"index": 0, "delta": {},

                             "finish_reason": map_anthropic_stop_reason(sr)}]

            });

            if reported_output || st.has_usage_counts() {
                if let Some(usage) = st.openai_usage() {
                    v["usage"] = usage;
                }
            }

            out.push(sse::data_frame(&v.to_string()));
        }

        "message_stop" => {
            st.terminated = true;
            out.push(format!("data: {}\n\n", crate::SSE_DONE));
        }

        "error" => {
            st.terminated = true;
            let error = chunk.get("error");
            let message = error
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("the upstream stream failed");
            let kind = error
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("upstream_error");
            out.push(sse::data_frame(
                &json!({"error": {"message": message, "type": kind, "code": Value::Null}})
                    .to_string(),
            ));
            out.push(format!("data: {}\n\n", crate::SSE_DONE));
        }

        _ => {}
    }

    Ok(out)
}
