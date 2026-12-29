use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use mr_core::{Dialect, RouteKind};
use serde_json::{json, Map, Value};

use crate::openai::{flatten_text, pivot_response_to_anthropic, rewrite_model};
use crate::sse;
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest, SSE_DONE};

fn malformed_request(detail: impl Into<String>) -> TranslateError {
    TranslateError::MalformedRequest {
        dialect: "openai",
        detail: detail.into(),
    }
}

const REASONING_INCLUDE: &str = "reasoning.encrypted_content";

pub fn from_pivot_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let raw_v: Value =
        serde_json::from_slice(body).map_err(|e| malformed_request(e.to_string()))?;
    let v = if ctx.client_dialect == mr_core::dialect::Dialect::Anthropic
        && raw_v
            .as_object()
            .is_some_and(|obj| obj.get("input").is_none())
    {
        crate::openai::to_pivot_request(ctx, body)?.value
    } else {
        raw_v
    };
    let obj = v
        .as_object()
        .ok_or_else(|| malformed_request("request body must be a JSON object"))?;

    let mut out = match obj.get("messages").and_then(Value::as_array) {
        Some(messages) => pivot_messages_to_responses(ctx, obj, messages),
        None if obj.get("input").is_some() => Value::Object(obj.clone()),
        None => {
            return Err(malformed_request(
                "request body has neither `messages` nor `input`",
            ))
        }
    };

    if let Some(map) = out.as_object_mut() {
        map.insert("stream".into(), json!(true));
        map.insert("store".into(), json!(false));
        let mut include = map
            .get("include")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !include
            .iter()
            .any(|value| value.as_str() == Some(REASONING_INCLUDE))
        {
            include.push(json!(REASONING_INCLUDE));
        }
        map.insert("include".into(), Value::Array(include));
    }
    rewrite_model(&mut out, ctx.upstream_model);
    if out
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::is_empty)
        .unwrap_or(false)
    {
        out["input"] = json!([{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": ""}],
        }]);
    }

    let bytes = serde_json::to_vec(&out).map_err(|e| malformed_request(e.to_string()))?;
    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: true,
        path_override: None,
    })
}

fn pivot_messages_to_responses(
    ctx: &TranslateCtx<'_>,
    obj: &Map<String, Value>,
    messages: &[Value],
) -> Value {
    let mut instructions = String::new();
    let mut input: Vec<Value> = Vec::new();
    let mut conversation_began = false;
    for message in messages {
        message_into_items(message, &mut instructions, &mut input, !conversation_began);
        conversation_began |= !is_instruction_role(message);
    }

    let mut out = Map::new();
    if !instructions.is_empty() {
        out.insert("instructions".into(), json!(instructions));
    }
    out.insert("input".into(), Value::Array(input));

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        let tools: Vec<Value> = tools.iter().filter_map(tool_declaration).collect();
        if !tools.is_empty() {
            out.insert("tools".into(), Value::Array(tools));
        }
    }
    if let Some(choice) = obj.get("tool_choice").and_then(tool_choice) {
        out.insert("tool_choice".into(), choice);
    }
    copy_field(obj, "temperature", &mut out);
    copy_field(obj, "top_p", &mut out);
    copy_field(obj, "parallel_tool_calls", &mut out);
    if let Some(effort) = obj.get("reasoning_effort").and_then(Value::as_str) {
        out.insert("reasoning".into(), json!({"effort": effort}));
    }
    if let Some(text) = obj.get("response_format").and_then(text_format) {
        out.insert("text".into(), text);
    }
    if let Some(session) = ctx.session_id.map(str::to_owned).or_else(|| {
        obj.get("prompt_cache_key")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }) {
        out.insert("prompt_cache_key".into(), json!(session));
    }
    Value::Object(out)
}

fn is_instruction_role(message: &Value) -> bool {
    matches!(
        message.get("role").and_then(Value::as_str),
        Some("system") | Some("developer")
    )
}

fn message_into_items(
    message: &Value,
    instructions: &mut String,
    out: &mut Vec<Value>,
    leading: bool,
) {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    let null = Value::Null;
    let content = message.get("content").unwrap_or(&null);
    match role {
        "system" | "developer" => {
            let text = flatten_text(content);
            if text.is_empty() {
                return;
            }
            if leading {
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(&text);
            } else {
                out.push(json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": text}],
                }));
            }
        }
        "tool" => {
            let call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            out.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": flatten_text(content),
            }));
        }
        "assistant" => {
            if let Some(text) = message
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                out.push(json!({
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": text}],
                }));
            }
            if let Some(parts) = content_parts("assistant", content) {
                if !parts.is_empty() {
                    out.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": parts,
                    }));
                }
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    out.push(function_call_item(call));
                }
            }
        }
        _ => {
            if let Some(parts) = content_parts("user", content) {
                if !parts.is_empty() {
                    out.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": parts,
                    }));
                }
            }
        }
    }
}

fn function_call_item(call: &Value) -> Value {
    let function = call.get("function").unwrap_or(&Value::Null);
    json!({
        "type": "function_call",
        "call_id": call.get("id").and_then(Value::as_str).unwrap_or_default(),
        "name": function.get("name").and_then(Value::as_str).unwrap_or_default(),
        "arguments": function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    })
}

fn content_parts(role: &str, content: &Value) -> Option<Vec<Value>> {
    let text_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    match content {
        Value::String(s) => {
            if s.is_empty() {
                None
            } else {
                Some(vec![json!({"type": text_type, "text": s})])
            }
        }
        Value::Array(parts) => {
            let mut out = Vec::new();
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        out.push(json!({
                            "type": text_type,
                            "text": part.get("text").and_then(Value::as_str).unwrap_or_default(),
                        }));
                    }
                    Some("image_url") => {
                        let image = part.get("image_url");
                        let url = image
                            .and_then(|i| i.get("url"))
                            .and_then(Value::as_str)
                            .or_else(|| image.and_then(Value::as_str));
                        if let Some(url) = url {
                            let mut rewritten = json!({"type": "input_image", "image_url": url});
                            if let Some(detail) = image.and_then(|i| i.get("detail")) {
                                rewritten["detail"] = detail.clone();
                            }
                            out.push(rewritten);
                        }
                    }
                    Some("input_text") | Some("input_image") | Some("input_file") => {
                        out.push(part.clone());
                    }
                    _ => {}
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn tool_declaration(tool: &Value) -> Option<Value> {
    match tool.get("type").and_then(Value::as_str) {
        Some("function") => {
            let function = tool.get("function").unwrap_or(tool);
            let name = function.get("name").and_then(Value::as_str)?;
            let mut out = Map::new();
            out.insert("type".into(), json!("function"));
            out.insert("name".into(), json!(name));
            if let Some(description) = function.get("description").filter(|v| !v.is_null()) {
                out.insert("description".into(), description.clone());
            }
            if let Some(parameters) = function.get("parameters") {
                out.insert("parameters".into(), parameters.clone());
            }
            if let Some(strict) = function.get("strict").filter(|v| !v.is_null()) {
                out.insert("strict".into(), strict.clone());
            }
            Some(Value::Object(out))
        }
        Some(_) => Some(tool.clone()),
        None => None,
    }
}

fn tool_choice(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(_) => Some(choice.clone()),
        Value::Object(obj) => {
            match obj
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                Some(name) => Some(json!({"type": "function", "name": name})),
                None if obj.contains_key("type") => Some(choice.clone()),
                None => None,
            }
        }
        _ => None,
    }
}

fn text_format(format: &Value) -> Option<Value> {
    match format.get("type").and_then(Value::as_str)? {
        "text" => Some(json!({"format": {"type": "text"}})),
        "json_object" => Some(json!({"format": {"type": "json_object"}})),
        "json_schema" => {
            let schema = format.get("json_schema")?;
            let mut out = Map::new();
            out.insert("type".into(), json!("json_schema"));
            for key in ["name", "description", "schema", "strict"] {
                if let Some(value) = schema.get(key).filter(|v| !v.is_null()) {
                    out.insert(key.into(), value.clone());
                }
            }
            Some(json!({"format": Value::Object(out)}))
        }
        _ => None,
    }
}

fn copy_field(src: &Map<String, Value>, key: &str, dst: &mut Map<String, Value>) {
    if let Some(value) = src.get(key).filter(|v| !v.is_null()) {
        dst.insert(key.to_string(), value.clone());
    }
}

fn malformed_response(detail: impl Into<String>) -> TranslateError {
    TranslateError::MalformedResponse {
        dialect: "responses",
        detail: detail.into(),
    }
}

fn responses_object(text: &str) -> Result<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(malformed_response("empty response body"));
    }
    if trimmed.starts_with('{') {
        let value: Value =
            serde_json::from_str(trimmed).map_err(|e| malformed_response(e.to_string()))?;
        if let Some(response) = value.get("response") {
            return Ok(response.clone());
        }
        return Ok(value);
    }
    fold_responses_stream(trimmed)
}

fn fold_responses_stream(text: &str) -> Result<Value> {
    let mut terminal: Option<Value> = None;
    let mut error: Option<Value> = None;
    let mut items: BTreeMap<u64, Value> = BTreeMap::new();
    let mut text_by_index: BTreeMap<u64, String> = BTreeMap::new();
    let mut meta = Map::new();
    let mut status = "completed".to_string();
    let mut usage: Option<Value> = None;

    for line in text.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .unwrap_or(line.trim())
            .trim();
        if candidate.is_empty() || candidate == SSE_DONE {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        if let Some(response) = event.get("response") {
            for key in ["id", "object", "model", "created_at"] {
                if let Some(value) = response.get(key) {
                    meta.insert(key.to_string(), value.clone());
                }
            }
            if let Some(value) = response.get("status").and_then(Value::as_str) {
                status = value.to_string();
            }
            if let Some(value) = response.get("usage").filter(|u| !u.is_null()) {
                usage = Some(value.clone());
            }
        }
        match event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "response.output_item.added" | "response.output_item.done" => {
                if let (Some(index), Some(item)) = (
                    event.get("output_index").and_then(Value::as_u64),
                    event.get("item"),
                ) {
                    items.insert(index, item.clone());
                }
            }
            "response.output_text.delta" => {
                text_by_index
                    .entry(output_index(&event))
                    .or_default()
                    .push_str(
                        event
                            .get("delta")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
            }
            "response.completed" | "response.incomplete" => {
                terminal = event.get("response").cloned();
            }
            "response.failed" => match event.get("response").and_then(|r| r.get("error")) {
                Some(err) => error = Some(err.clone()),
                None => terminal = event.get("response").cloned(),
            },
            "error" => error = Some(event.clone()),
            _ => {}
        }
    }

    if let Some(err) = error {
        return Ok(json!({"error": err}));
    }
    if let Some(response) = terminal {
        return Ok(response);
    }

    let output: Vec<Value> = items
        .into_iter()
        .map(|(index, mut item)| {
            if item.get("type").and_then(Value::as_str) == Some("message") {
                if let Some(accumulated) = text_by_index.get(&index).filter(|t| !t.is_empty()) {
                    item["content"] = json!([{"type": "output_text", "text": accumulated}]);
                }
            }
            item
        })
        .collect();
    let mut response = Map::new();
    response.insert("object".into(), json!("response"));
    response.insert("status".into(), json!(status));
    for (key, value) in meta {
        response.insert(key, value);
    }
    if let Some(value) = usage {
        response.insert("usage".into(), value);
    }
    response.insert("output".into(), Value::Array(output));
    Ok(Value::Object(response))
}

fn output_index(event: &Value) -> u64 {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

pub fn responses_to_pivot(ctx: &TranslateCtx<'_>, response: &Value) -> Value {
    let mut text = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for item in response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                        text.push_str(part_text);
                    }
                }
            }
            Some("function_call") => tool_calls.push(json!({
                "id": item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .unwrap_or_default(),
                "type": "function",
                "function": {
                    "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "arguments": item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                },
            })),
            _ => {}
        }
    }

    let finish_reason = finish_reason(response);
    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if text.is_empty() && !tool_calls.is_empty() {
        message.insert("content".into(), Value::Null);
    } else {
        message.insert("content".into(), json!(text));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }

    json!({
        "id": response
            .get("id")
            .cloned()
            .unwrap_or_else(|| json!(format!("chatcmpl-{}", mr_core::ids::new_id()))),
        "object": "chat.completion",
        "created": response
            .get("created_at")
            .cloned()
            .unwrap_or_else(|| json!(mr_core::ids::now_millis() / 1000)),
        "model": response
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(ctx.upstream_model),
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
        "usage": pivot_usage(response.get("usage")),
    })
}

fn finish_reason(response: &Value) -> &'static str {
    let has_tool_calls = response
        .get("output")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .any(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
        })
        .unwrap_or(false);
    match response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
    {
        "incomplete" => match response
            .get("incomplete_details")
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
        {
            Some("content_filter") => "content_filter",
            _ => "length",
        },
        "failed" => "stop",
        _ if has_tool_calls => "tool_calls",
        _ => "stop",
    }
}

fn pivot_usage(usage: Option<&Value>) -> Value {
    let input = usage
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = usage
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(input.saturating_add(output));
    let cached = usage
        .and_then(|u| u.get("input_tokens_details"))
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "total_tokens": total,
        "prompt_tokens_details": {"cached_tokens": cached},
    })
}

fn to_bytes(value: Value) -> Result<Bytes> {
    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|e| malformed_response(e.to_string()))
}

pub fn to_pivot_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let text = std::str::from_utf8(body).map_err(|e| malformed_response(e.to_string()))?;
    let response = responses_object(text)?;

    if ctx.route == RouteKind::Responses {
        return to_bytes(response);
    }
    if response.get("error").is_some() && response.get("output").is_none() {
        return to_bytes(response);
    }

    let pivot = responses_to_pivot(ctx, &response);
    let out = match ctx.client_dialect {
        Dialect::Anthropic => pivot_response_to_anthropic(&pivot)?,
        _ => pivot,
    };
    to_bytes(out)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
    announced: bool,
}

#[derive(Debug, Clone)]
struct ResponseStreamState {
    id: String,
    model: String,
    created: i64,
    tool_calls: Vec<ToolCall>,
    tool_index: HashMap<String, usize>,
    finish_reason: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    usage_seen: bool,
    sent_role: bool,
    done: bool,
    anthropic: crate::openai::AnthropicStreamState,
}

impl ResponseStreamState {
    fn new(ctx: &TranslateCtx<'_>) -> Self {
        Self {
            id: format!("chatcmpl-{}", mr_core::ids::new_id()),
            model: ctx.upstream_model.to_string(),
            created: mr_core::ids::now_millis() / 1000,
            tool_calls: Vec::new(),
            tool_index: HashMap::new(),
            finish_reason: "stop".to_string(),
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
            usage_seen: false,
            sent_role: false,
            done: false,
            anthropic: crate::openai::AnthropicStreamState::new(ctx.upstream_model),
        }
    }
}

#[derive(Debug)]
pub struct Translator {
    state: Option<ResponseStreamState>,
    closed: bool,
}

impl Translator {
    pub fn new() -> Self {
        Self {
            state: None,
            closed: false,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.closed || self.state.as_ref().map(|state| state.done).unwrap_or(false)
    }

    pub fn translate(&mut self, ctx: &TranslateCtx<'_>, data: &str) -> Result<Vec<String>> {
        translate_event(&mut self.state, ctx, data)
    }

    pub fn finish(&mut self, ctx: &TranslateCtx<'_>) -> Vec<String> {
        if self.is_finished() || ctx.is_passthrough() {
            return Vec::new();
        }
        self.closed = true;
        self.state = None;
        error_frames(
            ctx,
            &json!({
                "message": "the upstream stream ended before the answer finished",
                "type": "upstream_error",
                "code": "stream_truncated",
            }),
        )
    }
}

impl Default for Translator {
    fn default() -> Self {
        Self::new()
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

fn capture_response(state: &mut ResponseStreamState, response: &Value) {
    if let Some(id) = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        state.id = id.to_string();
    }
    if let Some(model) = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
    {
        state.model = model.to_string();
    }
    if let Some(created) = response.get("created_at").and_then(Value::as_i64) {
        state.created = created;
    }
    if let Some(usage) = response.get("usage").filter(|usage| !usage.is_null()) {
        state.prompt_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(state.prompt_tokens);
        state.completion_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(state.completion_tokens);
        state.cached_tokens = usage
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(state.cached_tokens);
        state.usage_seen = true;
    }
}

fn tool_slot(state: &mut ResponseStreamState, event: &Value) -> usize {
    let key = event
        .get("item_id")
        .and_then(Value::as_str)
        .or_else(|| event.get("call_id").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| format!("output_{}", output_index(event)));
    if let Some(&index) = state.tool_index.get(&key) {
        return index;
    }
    state.tool_calls.push(ToolCall {
        id: key.clone(),
        ..ToolCall::default()
    });
    let index = state.tool_calls.len() - 1;
    state.tool_index.insert(key, index);
    index
}

fn classify(state: &mut ResponseStreamState, event: &Value) -> Step {
    if let Some(response) = event.get("response") {
        capture_response(state, response);
    }
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "response.output_text.delta" => Step::Text(
            event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            Step::Reasoning(
                event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            )
        }
        "response.output_item.added" | "response.output_item.done" => {
            let Some(item) = event.get("item") else {
                return Step::Ignored;
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Step::Ignored;
            }
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| item.get("call_id").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .or_else(|| item.get("id").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let index = match state.tool_index.get(&item_id) {
                Some(&index) => index,
                None => {
                    state.tool_calls.push(ToolCall {
                        id: call_id.clone(),
                        name: name.clone(),
                        arguments: String::new(),
                        announced: false,
                    });
                    let index = state.tool_calls.len() - 1;
                    state.tool_index.insert(item_id, index);
                    index
                }
            };
            let call = &mut state.tool_calls[index];
            if call.id.is_empty() {
                call.id = call_id;
            }
            if call.name.is_empty() {
                call.name = name;
            }
            if !call.announced && (kind == "response.output_item.added" || !call.name.is_empty()) {
                call.announced = true;
                return Step::ToolOpen {
                    index,
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: String::new(),
                };
            }
            if call.arguments.is_empty() && !arguments.is_empty() {
                call.arguments = arguments.clone();
                return Step::ToolArgs { index, arguments };
            }
            Step::Ignored
        }
        "response.function_call_arguments.delta" => {
            let arguments = event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if arguments.is_empty() {
                return Step::Ignored;
            }
            let index = tool_slot(state, event);
            state.tool_calls[index].arguments.push_str(arguments);
            Step::ToolArgs {
                index,
                arguments: arguments.to_string(),
            }
        }
        "response.function_call_arguments.done" => {
            let arguments = event
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let index = tool_slot(state, event);
            let call = &mut state.tool_calls[index];
            if call.arguments.is_empty() && !arguments.is_empty() {
                call.arguments = arguments.to_string();
                return Step::ToolArgs {
                    index,
                    arguments: arguments.to_string(),
                };
            }
            if arguments.len() > call.arguments.len() {
                call.arguments = arguments.to_string();
            }
            Step::Ignored
        }
        "response.completed" | "response.incomplete" | "response.failed" => {
            if kind == "response.failed" {
                if let Some(error) = event.get("response").and_then(|r| r.get("error")) {
                    return Step::Error(error.clone());
                }
            }
            let response = event.get("response").unwrap_or(event);
            state.finish_reason = finish_reason(response).to_string();
            Step::Finish
        }
        "error" => Step::Error(event.clone()),
        _ => Step::Ignored,
    }
}

fn with_role(state: &mut ResponseStreamState, mut delta: Value) -> Value {
    if !state.sent_role {
        if let Some(obj) = delta.as_object_mut() {
            obj.insert("role".into(), json!("assistant"));
        }
        state.sent_role = true;
    }
    delta
}

fn pivot_chunk(state: &ResponseStreamState, delta: Value) -> Value {
    json!({
        "id": state.id,
        "object": "chat.completion.chunk",
        "created": state.created,
        "model": state.model,
        "choices": [{"index": 0, "delta": delta}],
    })
}

fn final_chunk(state: &ResponseStreamState) -> Value {
    let mut value = json!({
        "id": state.id,
        "object": "chat.completion.chunk",
        "created": state.created,
        "model": state.model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": state.finish_reason}],
    });
    if state.usage_seen {
        value["usage"] = json!({
            "prompt_tokens": state.prompt_tokens,
            "completion_tokens": state.completion_tokens,
            "total_tokens": state.prompt_tokens.saturating_add(state.completion_tokens),
            "prompt_tokens_details": {"cached_tokens": state.cached_tokens},
        });
    }
    value
}

fn error_to_client(error: &Value) -> Value {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the upstream stream failed");
    let kind = match error.get("type").and_then(Value::as_str) {
        Some(kind) if kind != "error" => kind,
        _ => "upstream_error",
    };
    json!({
        "error": {
            "message": message,
            "type": kind,
            "code": error.get("code").cloned().unwrap_or(Value::Null),
        }
    })
}

fn error_frames(ctx: &TranslateCtx<'_>, error: &Value) -> Vec<String> {
    let body = error_to_client(error);
    match ctx.client_dialect {
        Dialect::Anthropic => vec![sse::named_frame("error", &body.to_string())],
        _ => vec![
            sse::data_frame(&body.to_string()),
            sse::data_frame(SSE_DONE),
        ],
    }
}

fn frames_for(
    ctx: &TranslateCtx<'_>,
    state: &mut ResponseStreamState,
    chunks: Vec<Value>,
    terminate: bool,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for value in chunks {
        let payload = value.to_string();
        match ctx.client_dialect {
            Dialect::Anthropic => out.extend(crate::openai::translate_chunk_for(
                &mut state.anthropic,
                ctx,
                &payload,
            )?),
            _ => out.push(sse::data_frame(&payload)),
        }
    }
    if terminate {
        match ctx.client_dialect {
            Dialect::Anthropic => out.extend(crate::openai::translate_chunk_for(
                &mut state.anthropic,
                ctx,
                SSE_DONE,
            )?),
            _ => out.push(sse::data_frame(SSE_DONE)),
        }
    }
    Ok(out)
}

fn is_terminal_event(data: &str) -> bool {
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    matches!(
        event.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete" | "response.failed" | "error")
    )
}

fn translate_event(
    slot: &mut Option<ResponseStreamState>,
    ctx: &TranslateCtx<'_>,
    data: &str,
) -> Result<Vec<String>> {
    let trimmed = data.trim();
    let candidate = trimmed.strip_prefix("data:").unwrap_or(trimmed).trim();
    if candidate.is_empty() {
        return Ok(Vec::new());
    }
    if ctx.route == RouteKind::Responses {
        if candidate == SSE_DONE {
            return Ok(Vec::new());
        }
        if !slot.as_ref().map(|state| state.done).unwrap_or(false) && is_terminal_event(candidate) {
            slot.get_or_insert_with(|| ResponseStreamState::new(ctx))
                .done = true;
        }
        return Ok(vec![candidate.to_owned()]);
    }

    {
        if candidate == SSE_DONE {
            return match slot.as_mut().filter(|state| !state.done) {
                Some(state) => {
                    state.finish_reason = "stop".to_string();
                    state.done = true;
                    let mut chunks = Vec::new();
                    if !state.sent_role {
                        let delta = with_role(state, json!({}));
                        chunks.push(pivot_chunk(state, delta));
                    }
                    chunks.push(final_chunk(state));
                    frames_for(ctx, state, chunks, true)
                }
                None => Ok(Vec::new()),
            };
        }
        if slot.as_ref().map(|state| state.done).unwrap_or(false) {
            *slot = None;
        }
        let state = slot.get_or_insert_with(|| ResponseStreamState::new(ctx));
        let Ok(event) = serde_json::from_str::<Value>(candidate) else {
            return Ok(Vec::new());
        };

        let mut chunks: Vec<Value> = Vec::new();
        let mut terminate = false;
        match classify(state, &event) {
            Step::Text(text) => {
                if !text.is_empty() {
                    let delta = with_role(state, json!({"content": text}));
                    chunks.push(pivot_chunk(state, delta));
                }
            }
            Step::Reasoning(text) => {
                if !text.is_empty() {
                    let delta = with_role(state, json!({"reasoning_content": text}));
                    chunks.push(pivot_chunk(state, delta));
                }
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
                chunks.push(pivot_chunk(state, delta));
            }
            Step::ToolArgs { index, arguments } => {
                let delta = with_role(
                    state,
                    json!({"tool_calls": [{
                        "index": index,
                        "function": {"arguments": arguments},
                    }]}),
                );
                chunks.push(pivot_chunk(state, delta));
            }
            Step::Finish => {
                if !state.sent_role {
                    let delta = with_role(state, json!({}));
                    chunks.push(pivot_chunk(state, delta));
                }
                state.done = true;
                chunks.push(final_chunk(state));
                terminate = true;
            }
            Step::Error(error) => {
                state.done = true;
                return Ok(error_frames(ctx, &error));
            }
            Step::Ignored => {}
        }
        frames_for(ctx, state, chunks, terminate)
    }
}
