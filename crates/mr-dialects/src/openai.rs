//! The OpenAI Chat Completions pivot, and the Anthropic direction of the pair.
//!
//! ## Why Chat Completions is the pivot
//!
//! Both reference routers converge on Chat Completions as the intermediate shape, because it is the
//! dialect with the most providers and the simplest content model. Following that convention means
//! every provider needs at most one hop from a familiar shape rather than one bridge per pair.
//!
//! ## Where pivoting is not used
//!
//! Pivoting twice loses information. An Anthropic `thinking` block, a `cache_control` breakpoint
//! and a `redacted_thinking` block have no Chat Completions equivalent, and a round trip through
//! the pivot destroys them. The relay therefore forwards Anthropic-to-Anthropic traffic verbatim
//! and never calls this module for it; this module exists for the genuine mismatches, and it
//! preserves the information it can rather than pretending the shapes are equivalent.
//!
//! ## Error philosophy
//!
//! A field this module does not understand is **preserved in the request** rather than dropped,
//! wherever the upstream might accept it, and dropped only where forwarding it would cause a
//! rejection. Silently discarding an unknown tool parameter or a `response_format` would produce a
//! subtly wrong answer rather than a clear error, which is the worse failure.

use bytes::Bytes;
use mr_core::RouteKind;
use serde_json::{json, Map, Value};

use crate::sse::{self, Framer};
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest};

/// An OpenAI Chat Completions request, normalised from whichever dialect the client used.
#[derive(Debug, Clone)]
pub struct PivotRequest {
    /// The Chat Completions request object.
    pub value: Value,
    /// Whether the client asked for a streamed response.
    pub stream: bool,
}

impl PivotRequest {
    /// The requested model, if present.
    pub fn model(&self) -> Option<&str> {
        self.value.get("model").and_then(Value::as_str)
    }

    /// The `messages` array, or an empty slice.
    pub fn messages(&self) -> &[Value] {
        self.value
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The `tools` array, or an empty slice.
    pub fn tools(&self) -> &[Value] {
        self.value
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Normalise a client request body into the Chat Completions pivot.
///
/// Accepts a Chat Completions body unchanged, or an Anthropic Messages body via
/// [`anthropic_request_into_pivot`]. When the caller is already an OpenAI client this is a single
/// parse with no restructuring, which is the shape used when a *non*-OpenAI upstream needs the
/// pivot.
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

/// Carry a router's routing language across the translation into Chat Completions.
///
/// None of these fields means anything in Anthropic Messages. A caller that sends them is talking
/// to a router — OpenRouter is the one that documents them — rather than to a single model, and
/// dropping them would silently remove the only control it has over which upstream serves the
/// request. They are not interpreted here: whatever the router understands is its business, and
/// what this function must not do is decide that an unknown field is not worth forwarding.
///
/// * `provider` (provider selection: `order`, `only`, `ignore`, `sort`, `max_price`, …) and
///   `plugins` (the auto router's allow and exclude lists, context compression) pass through
///   verbatim; Chat Completions has no field of either name to collide with.
/// * `models` is the Chat Completions fallback array, so a caller that wrote it already wrote the
///   right thing and it is copied as-is.
/// * `fallbacks` is the Anthropic-shaped spelling of the same idea: a list of entries whose only
///   field is `model`. Chat Completions has no such field, and forwarding it would be an
///   unrecognised argument, so it becomes `models`, led by the model this request resolved to —
///   the primary the caller asked for. A caller that sent both is left with the `models` it wrote,
///   because the upstream rejects the pair and inventing an order for them would be guessing.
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
        // The documented entry is `{"model": "..."}`. A bare string is not what the router's own
        // clients send, but reading one costs nothing and forwarding it costs an extra model.
        entry
            .as_str()
            .or_else(|| entry.get("model").and_then(Value::as_str))
            .map(|model| Value::String(model.to_owned()))
    }));
    if models.len() > 1 {
        out.insert("models".into(), Value::Array(models));
    }
}

/// Translate an Anthropic Messages request object into a Chat Completions request.
///
/// Handles the four things that actually differ: the system prompt is a top-level field rather than
/// a message; content is a list of typed blocks rather than a string; `tool_use` / `tool_result`
/// blocks become `tool_calls` and `tool` role messages; and `max_tokens` is mandatory in Anthropic
/// but optional in OpenAI.
pub fn anthropic_request_into_pivot(
    ctx: &TranslateCtx<'_>,
    obj: &Map<String, Value>,
) -> Result<PivotRequest> {
    let mut out = Map::new();
    out.insert("model".into(), json!(ctx.upstream_model));

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    // Anthropic requires max_tokens; Chat Completions does not, so it is passed through when
    // present and simply omitted when absent rather than being invented.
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

    // A top-level system prompt becomes the leading system message, which is where Chat
    // Completions expects it and where upstream prompt caches key on it.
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
                    // A user turn that carries tool_result blocks is, in Chat Completions terms,
                    // one `tool` message per result. Emitting them before any text keeps the
                    // ordering the model expects.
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
                        // Chat Completions permits null content when tool calls are present, and
                        // some providers reject a missing field instead of a null one.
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

/// Convert an Anthropic `thinking` / `output_config.effort` pair into an OpenAI `reasoning_effort`.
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

/// Convert an Anthropic tool definition to a Chat Completions function definition.
fn anthropic_tool_to_openai(tool: &Value) -> Value {
    let name = tool.get("name").cloned().unwrap_or(json!(""));
    let description = tool.get("description").cloned().unwrap_or(json!(""));
    // Anthropic calls it `input_schema`, Chat Completions calls it `parameters`, and both want the
    // wrapper object. A missing schema defaults to an empty object rather than being omitted,
    // because several providers reject a function with no parameters field at all.
    let parameters = tool
        .get("input_schema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({
        "type": "function",
        "function": {"name": name, "description": description, "parameters": parameters}
    })
}

/// Convert Anthropic `tool_choice` to the Chat Completions equivalent.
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

/// Split an Anthropic content-block array into Chat Completions pieces.
///
/// Returns `(content, tool_calls, tool_result_messages)`. `content` is `None` when the turn carried
/// no renderable text, which is the signal to emit `content: null` rather than an empty string.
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
                // Anthropic carries base64 images in a `source` object; Chat Completions wants a
                // data URL. Forwarding the source verbatim would be rejected by every provider.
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
                        // Chat Completions requires the arguments as a JSON *string*, not an
                        // object. Getting this wrong is the single most common source of
                        // malformed-tool-call errors on this hop.
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    }
                }));
            }
            Some("tool_result") => {
                let text = flatten_text(b.get("content").unwrap_or(&Value::Null));
                let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                // Chat Completions has no error flag on a tool message, so the convention both
                // reference routers use is a textual marker that models reliably understand.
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
                // No Chat Completions equivalent. Dropping it is lossy but correct: forwarding an
                // unknown block type would be rejected outright.
            }
            _ => {
                // Unknown block types are skipped rather than fatal, so a provider adding one does
                // not break routing for that provider entirely.
            }
        }
    }

    let content = if content_parts.is_empty() {
        None
    } else if content_parts.len() == 1 && content_parts[0].get("type") == Some(&json!("text")) {
        // Collapse a single text block to a plain string: some providers reject the array form
        // for a message that has only text.
        content_parts[0].get("text").cloned()
    } else {
        Some(Value::Array(content_parts))
    };

    (content, tool_calls, tool_results)
}

/// Convert an Anthropic image block into a data URL.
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

/// Flatten Anthropic's string-or-block-array content into plain text.
///
/// Used for the system prompt and for tool results, both of which may be either shape.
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

/// Rewrite the `model` field in place, leaving everything else untouched.
///
/// Kept separate from translation so the relay can retarget a model without parsing the rest of the
/// body when only the name differs.
pub fn rewrite_model(v: &mut Value, model: &str) {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("model".into(), json!(model));
    }
}

/// Whether the pivot body asks for a stream.
pub fn pivot_wants_stream(v: &Value) -> bool {
    v.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------
// OpenAI pivot -> Anthropic Messages
// ---------------------------------------------------------------------------------------------

/// Convert an Anthropic Messages request body into a Chat Completions request body.
///
/// This is the "Anthropic client, OpenAI upstream" direction: a Claude Code session pointed at an
/// OpenAI-compatible provider. It normalises through the pivot and re-serialises, which is the cost
/// paid for the mismatch.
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

/// Convert a Chat Completions response body into an Anthropic Messages response body.
pub fn to_anthropic_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let v: Value = serde_json::from_slice(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "openai",
        detail: e.to_string(),
    })?;
    let mut state = AnthropicStreamState::default();
    let out = pivot_response_to_anthropic(ctx, &v, &mut state)?;
    serde_json::to_vec(&out)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "openai",
            detail: e.to_string(),
        })
}

/// Convert one Chat Completions response object into an Anthropic Messages response object.
pub fn pivot_response_to_anthropic(
    _ctx: &TranslateCtx<'_>,
    v: &Value,
    _state: &mut AnthropicStreamState,
) -> Result<Value> {
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());

    let message = choice.and_then(|c| c.get("message"));
    let mut content: Vec<Value> = Vec::new();

    // Reasoning content has to be emitted before the answer, because an Anthropic client renders
    // blocks in order and a thinking block after the text reads as the model contradicting itself.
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
        // Some OpenAI-compatible providers return `content` as an array of parts rather than a
        // string. Dropping it silently would yield an empty assistant message with `end_turn`.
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
            // Anthropic wants `input` as an object, while Chat Completions supplies `arguments` as
            // a JSON string. A string that will not parse becomes an empty object rather than
            // failing the whole response, because a broken tool call is better surfaced to the
            // model as an empty input than as a transport error.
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
    // Several OpenAI-compatible providers finish a tool-calling turn with `stop`. Reporting
    // `end_turn` next to `tool_use` blocks tells an Anthropic client the turn is over, so the
    // calls it was just handed are never run.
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

/// Map a Chat Completions `finish_reason` onto an Anthropic `stop_reason`.
pub fn map_finish_reason(reason: Option<&str>) -> Value {
    match reason {
        Some("length") => json!("max_tokens"),
        Some("tool_calls") | Some("function_call") => json!("tool_use"),
        Some("stop") | None => json!("end_turn"),
        Some("content_filter") => json!("refusal"),
        // An unrecognised reason becomes null rather than a guess: claiming `end_turn` for an
        // unknown stop would tell the client the answer is complete when it may not be.
        Some(_) => Value::Null,
    }
}

// ---------------------------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------------------------

/// Per-stream state for the OpenAI-pivot-to-Anthropic translation.
///
/// Anthropic's stream is a state machine with explicit `message_start`, `content_block_start`,
/// `content_block_delta`, `content_block_stop` and `message_stop` events, while Chat Completions
/// simply emits deltas. Rebuilding the Anthropic shape therefore needs to remember which block is
/// open and how many have been opened, which is what this holds.
#[derive(Debug, Default, Clone)]
pub struct AnthropicStreamState {
    /// A terminal event has already been sent.
    pub terminated: bool,
    /// Whether `message_start` has been emitted.
    pub started: bool,
    /// The index of the currently open content block, if any.
    pub open_block: Option<usize>,
    /// The type of the currently open block, so a change of type closes it correctly.
    pub open_block_type: Option<String>,
    /// How many blocks have been opened, which is the index of the next one.
    pub next_index: usize,
    /// Buffered tool calls in first-appearance order.
    pending_tools: Vec<PendingTool>,
    tool_indices: std::collections::HashMap<u64, usize>,
    tool_by_id: std::collections::HashMap<String, usize>,
    pending_tool_bytes: usize,
    finish_reason: Option<String>,
    output_tokens: u64,
    /// The model named in `message_start`, echoed on every later event where the client expects it.
    pub model: String,
    /// The message id, generated once so every event agrees.
    pub message_id: String,
    /// Prompt tokens seen so far, to fill `message_delta` usage.
    pub input_tokens: u64,
    /// Prompt tokens served from cache, to fill `message_delta` usage.
    pub cache_read_tokens: u64,
    /// Prompt tokens written to cache, to fill `message_delta` usage.
    pub cache_write_tokens: u64,
    /// Whether any tool-call delta has been emitted, which gates the no-splice guard.
    pub emitted_tool_calls: bool,
}

#[derive(Debug, Default, Clone)]
struct PendingTool {
    id: String,
    name: String,
    arguments: String,
}

impl AnthropicStreamState {
    /// A fresh state for one stream.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            message_id: format!("msg_{}", mr_core::ids::new_id()),
            ..Self::default()
        }
    }
}

/// Translate a Chat Completions SSE payload into Anthropic SSE payloads.
pub fn sse_to_anthropic(ctx: &TranslateCtx<'_>, data: &str) -> Result<Vec<String>> {
    // The state has to persist across frames; it lives in a thread-local keyed by nothing more
    // than "one relay task handles one stream end to end". Callers that own a per-stream state
    // use `sse_to_anthropic_for`, which is what the relay does.
    let out = STREAM_STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let state = slot.get_or_insert_with(|| AnthropicStreamState::new(ctx.upstream_model));
        translate_chunk(ctx, data, state)
    });
    // The stream is over once [DONE] has been translated. Dropping the slot here (on success and
    // on error alike) keeps the next stream this worker thread handles from inheriting
    // `started = true`, which suppresses its `message_start`, along with the previous stream's
    // id, model and block bookkeeping.
    if data.trim() == "[DONE]" {
        reset_stream_state();
    }
    out
}

/// [`sse_to_anthropic`] against stream state the caller owns.
///
/// The thread-local above keys a stream by nothing more than "one relay task handles one
/// stream end to end", and the relay runs a multi-threaded runtime: two streams in flight on
/// one worker thread share the cell, so the second stream inherits the first stream's
/// `started` flag, message id, open block and tool bookkeeping. That is corruption the
/// client sees in its own answer. Passing `Some` per stream is what removes it; `None` keeps
/// the previous behaviour for frame-by-frame callers.
pub fn sse_to_anthropic_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    slot: Option<&mut AnthropicStreamState>,
) -> Result<Vec<String>> {
    // No pre-parse here: `[DONE]` is not JSON, and an early parse would return before the
    // terminator arm below could close the message — an Anthropic client would never see
    // `message_stop`. Malformed frames are skipped inside `translate_chunk`, which is the same
    // place the thread-local arm has always skipped them.
    match slot {
        Some(state) => translate_chunk(ctx, data, state),
        None => STREAM_STATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            let state = slot.get_or_insert_with(|| AnthropicStreamState::new(ctx.upstream_model));
            let out = translate_chunk(ctx, data, state);
            // The stream is over once [DONE] is translated. Dropping the slot keeps the next
            // stream this worker handles from inheriting `started = true`, which would suppress
            // its `message_start`.
            if data.trim() == "[DONE]" {
                *slot = None;
            }
            out
        }),
    }
}

thread_local! {
    static STREAM_STATE: std::cell::RefCell<Option<AnthropicStreamState>> =
        const { std::cell::RefCell::new(None) };
}

/// Reset the thread-local stream state. Called when a stream ends so the next one starts clean.
pub fn reset_stream_state() {
    STREAM_STATE.with(|cell| *cell.borrow_mut() = None);
}

/// Frame one pivot chunk as Anthropic events against state the caller owns.
///
/// [`sse_to_anthropic`] reaches for the per-thread cell above. A dialect whose accumulation is
/// instead owned per stream (see `commandcode::Translator`) needs the same framing without touching
/// that cell, or it would reintroduce exactly the sharing it removed. This is that seam.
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
        // A malformed frame is skipped rather than aborting the stream: providers occasionally emit
        // a commentary line that is not JSON, and killing the response over it would be worse than
        // dropping one unusable frame.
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
            // Bound all retained provider-controlled strings, including metadata.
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

// ---------------------------------------------------------------------------------------------
// Anthropic Messages -> OpenAI pivot
// ---------------------------------------------------------------------------------------------

/// Convert an Anthropic Messages request into a Chat Completions request.
///
/// The public entry point used by the relay for an Anthropic client routed to an OpenAI provider.
pub fn from_pivot_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let pivot = to_pivot_request(ctx, body)?;
    let bytes = serde_json::to_vec(&pivot.value).map_err(|e| TranslateError::MalformedRequest {
        dialect: ctx.client_dialect.as_str(),
        detail: e.to_string(),
    })?;
    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: false,
        path_override: Some("chat/completions".to_string()),
    })
}

/// Convert an Anthropic Messages response body into a Chat Completions response body.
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

/// Convert an Anthropic Messages response object into a Chat Completions response object.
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
        // Chat Completions clients and providers both accept null here, and several reject an
        // empty string paired with tool calls.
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

/// OpenAI-compatible paths that report cached prompt tokens (including DeepSeek/vLLM/SGLang/SEA-LION).
const OPENAI_CACHE_READ_PATHS: &[&[&str]] = &[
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

fn usage_count(usage: &Value, paths: &[&[&str]]) -> Option<u64> {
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
    // Chat Completions' `prompt_tokens` is the inclusive total, while Anthropic's `input_tokens`
    // excludes the cached share, which it reports separately. Passing the total through as
    // `input_tokens` would count every cached token twice for a client that adds the fields.
    let cached_total = cache_read.saturating_add(cache_write).min(prompt_tokens);
    let input_tokens = prompt_tokens - cached_total;
    (
        input_tokens,
        output_tokens,
        cache_read.min(prompt_tokens),
        cache_write,
    )
}

/// Anthropic `usage` as a Chat Completions `usage` object.
///
/// Anthropic reports the prompt in three mutually exclusive parts — `input_tokens` (uncached),
/// `cache_read_input_tokens` and `cache_creation_input_tokens` — while Chat Completions'
/// `prompt_tokens` is the inclusive total and the cache split lives under
/// `prompt_tokens_details`. Copying only `input_tokens` across therefore loses every cached
/// token: the client sees a zero cache hit and prices the turn at the full input rate. Fold all
/// three into `prompt_tokens` and carry the split, so a client (and this gateway's own usage
/// tap) records the same numbers the upstream reported.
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

/// Map an Anthropic `stop_reason` onto a Chat Completions `finish_reason`.
pub fn map_anthropic_stop_reason(reason: Option<&str>) -> Value {
    match reason {
        Some("end_turn") | Some("stop_sequence") => json!("stop"),
        Some("max_tokens") => json!("length"),
        Some("tool_use") => json!("tool_calls"),
        Some("refusal") => json!("content_filter"),
        // A stream that ended without a reason is reported as a normal stop, because a null
        // finish_reason makes several clients treat the response as incomplete and retry.
        None => json!("stop"),
        Some(_) => json!("stop"),
    }
}

/// Per-stream state for Anthropic-to-pivot translation.
#[derive(Debug, Default)]
pub struct OpenAiStreamState {
    /// A terminal event has already been sent.
    pub terminated: bool,
    /// The id to echo on every chunk so a client correlating them sees one response.
    pub id: String,
    /// Whether the opening role chunk has been emitted.
    pub role_sent: bool,
    /// Tool-call index counter, since Chat Completions numbers tool calls positionally.
    pub next_tool_index: u64,
    /// Anthropic content-block index to Chat Completions tool index.
    pub tool_indices: std::collections::HashMap<u64, u64>,
    /// The model name to echo.
    pub model: String,
    /// Anthropic's uncached prompt tokens, reported on `message_start`.
    pub input_tokens: u64,
    /// Prompt tokens served from the provider's cache, reported on `message_start`.
    pub cache_read_tokens: u64,
    /// Prompt tokens the provider wrote to its cache, reported on `message_start`.
    pub cache_write_tokens: u64,
    /// Output tokens reported so far (on `message_delta`).
    pub output_tokens: u64,
    /// Whether any Anthropic frame has carried a `usage` object yet.
    pub usage_seen: bool,
}

impl OpenAiStreamState {
    /// A fresh state for one stream, with the id and model the client will see.
    pub fn new_for(model: impl Into<String>) -> Self {
        Self {
            id: format!("chatcmpl-{}", mr_core::ids::new_id()),
            model: model.into(),
            ..Default::default()
        }
    }

    /// Record the usage fields an Anthropic frame carries, keeping whatever a later frame omits
    /// and never letting a trailing zero overwrite a non-zero count from `message_start`.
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

    /// Whether any reported count is non-zero.
    fn has_usage_counts(&self) -> bool {
        self.input_tokens != 0
            || self.cache_read_tokens != 0
            || self.cache_write_tokens != 0
            || self.output_tokens != 0
    }

    /// Accumulated usage as a Chat Completions `usage` object, or `None` when nothing was reported.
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

/// Chat Completions frames from an Anthropic stream, accumulated in state the caller owns.
///
/// The thread-local below cannot separate two answers in flight on one worker thread, so the
/// relay owns one of these per stream instead. `None` keeps the previous behaviour for
/// frame-by-frame callers.
pub fn sse_to_openai_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: Option<&mut OpenAiStreamState>,
) -> Result<Vec<String>> {
    if let Some(st) = state {
        return sse_to_openai_chunk(ctx, data, st);
    }
    OPENAI_STREAM_STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let st = slot.get_or_insert_with(|| OpenAiStreamState::new_for(ctx.upstream_model));
        sse_to_openai_chunk(ctx, data, st)
    })
}

/// Translate an Anthropic SSE payload into Chat Completions SSE payloads.
/// Translate an Anthropic SSE payload into Chat Completions SSE payloads.
pub fn sse_to_openai(ctx: &TranslateCtx<'_>, data: &str) -> Result<Vec<String>> {
    // The state has to persist across frames; it lives in a thread-local keyed by nothing more
    // than "one relay task handles one stream end to end". Callers that own a per-stream state
    // use `sse_to_openai_for`, which is what the relay does.
    OPENAI_STREAM_STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let st = slot.get_or_insert_with(|| OpenAiStreamState::new_for(ctx.upstream_model));
        sse_to_openai_chunk(ctx, data, st)
    })
}

/// Chat Completions frames for one Anthropic stream frame, against state the caller owns.
fn sse_to_openai_chunk(
    _ctx: &TranslateCtx<'_>,
    data: &str,
    st: &mut OpenAiStreamState,
) -> Result<Vec<String>> {
    if st.terminated {
        return Ok(Vec::new());
    }
    // Anthropic frames carry an `event:` name that the caller strips when handing us `data`, so the

    // event type is re-derived from the payload's own `type` field, which is always present.

    let chunk: Value = match serde_json::from_str(data) {
        Ok(v) => v,

        Err(_) => return Ok(Vec::new()),
    };

    let kind = chunk.get("type").and_then(Value::as_str).unwrap_or("");

    let mut out = Vec::new();

    // Every Chat Completions stream opens with a role-only chunk, and clients depend on it to

    // initialise the message before any content arrives.

    if !st.role_sent && !chorus_is_terminal(kind) {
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

    // Anthropic reports the prompt (uncached, cache read and cache write) on `message_start` and
    // the output count on `message_delta`; remember both so the terminal chunk carries the whole
    // usage. Without this the client only ever sees `completion_tokens` and prices every prompt
    // token — and every cache hit — at nothing.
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

            // Emit the accumulated usage on the finish chunk: `message_start` carried the prompt
            // (and cache) counts and this frame carried the output count, so only the state has
            // the complete picture. A stream that reported nothing but zeroes still gets no
            // usage object, so an unreported stream records nothing rather than a row of zeroes.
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

        // A mid-stream upstream error has no Chat Completions chunk shape. Dropping it would leave
        // the client with a stream that just stops, so it rides as an error object ahead of the
        // terminator, the way the other dialects here report a failed stream.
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

thread_local! {
    static OPENAI_STREAM_STATE: std::cell::RefCell<Option<OpenAiStreamState>> =
        const { std::cell::RefCell::new(None) };
}

/// Reset the thread-local Anthropic-to-pivot stream state.
pub fn reset_openai_stream_state() {
    OPENAI_STREAM_STATE.with(|cell| *cell.borrow_mut() = None);
}

fn chorus_is_terminal(kind: &str) -> bool {
    matches!(kind, "message_stop")
}

/// A convenience for callers that hold a raw byte stream: frame it and translate each frame.
///
/// Returns the translated wire bytes and any frames that could not be decoded, so a caller can
/// decide whether to surface them.
pub fn translate_wire_chunk(
    ctx: &TranslateCtx<'_>,
    framer: &mut Framer,
    input: &[u8],
) -> Result<Vec<u8>> {
    framer.push(input);
    let mut out = Vec::new();
    while let Some((frame, _raw)) = framer.next_raw() {
        if frame.is_keepalive() {
            continue;
        }
        for payload in crate::translate_sse_data(ctx, &frame.data)? {
            out.extend_from_slice(payload.as_bytes());
        }
    }
    Ok(out)
}

/// The route a pivot request maps onto for a given dialect.
pub fn pivot_route_for(dialect: mr_core::Dialect) -> RouteKind {
    match dialect {
        mr_core::Dialect::Anthropic => RouteKind::Messages,
        mr_core::Dialect::Codex => RouteKind::Responses,
        _ => RouteKind::ChatCompletions,
    }
}
