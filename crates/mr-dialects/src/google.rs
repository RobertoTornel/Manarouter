use std::collections::HashMap;

use bytes::Bytes;
use mr_core::Dialect;
use serde_json::{json, Map, Value};

use crate::openai::{
    flatten_text, pivot_response_to_anthropic, pivot_wants_stream, rewrite_model, to_pivot_request,
    PivotRequest,
};
use crate::sse;
use crate::thought;
use crate::{Result, TranslateCtx, TranslateError, TranslatedRequest};

pub fn from_pivot_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let mut pivot = to_pivot_request(ctx, body)?;

    rewrite_model(&mut pivot.value, ctx.upstream_model);
    let model = pivot.model().unwrap_or(ctx.upstream_model);
    let stream = pivot_wants_stream(&pivot.value) || ctx.client_streaming;

    let mut gemini = build_body(&pivot);
    if ctx.upstream_dialect == Dialect::Antigravity {
        apply_antigravity_generation_defaults(&mut gemini, model);
    }

    let (path, out_body) = match ctx.upstream_dialect {
        Dialect::Antigravity => {
            let mut envelope = Map::new();
            envelope.insert("model".into(), json!(model));
            envelope.insert("request".into(), Value::Object(gemini));
            envelope.insert("userAgent".into(), json!("antigravity"));
            envelope.insert("requestType".into(), json!("agent"));
            envelope.insert("requestId".into(), json!(mr_core::ids::new_id()));
            let p = if stream {
                "v1internal:streamGenerateContent?alt=sse"
            } else {
                "v1internal:generateContent"
            };
            (p.to_string(), Value::Object(envelope))
        }
        _ => {
            let p = if stream {
                format!("models/{}:streamGenerateContent?alt=sse", model)
            } else {
                format!("models/{}:generateContent", model)
            };
            (p, Value::Object(gemini))
        }
    };

    let bytes = serde_json::to_vec(&out_body).map_err(|e| TranslateError::MalformedRequest {
        dialect: ctx.client_dialect.as_str(),
        detail: e.to_string(),
    })?;

    Ok(TranslatedRequest {
        body: Bytes::from(bytes),
        content_type: "application/json",
        force_stream: stream,
        path_override: Some(path),
    })
}

fn antigravity_thinking_level(model: &str) -> &'static str {
    if model.contains("-high") {
        "HIGH"
    } else if model.contains("-xhigh") {
        "XHIGH"
    } else if model.contains("-max") {
        "MAX"
    } else {
        "MEDIUM"
    }
}

fn apply_antigravity_generation_defaults(gemini: &mut Map<String, Value>, model: &str) {
    let gc = gemini
        .entry("generationConfig")
        .or_insert_with(|| json!({}));
    let Some(tc) = gc.as_object_mut() else {
        return;
    };
    tc.entry("maxOutputTokens")
        .or_insert_with(|| json!(262_144));
    let thinking = tc.entry("thinkingConfig").or_insert_with(|| json!({}));
    let Some(thinking) = thinking.as_object_mut() else {
        return;
    };
    thinking
        .entry("includeThoughts")
        .or_insert_with(|| json!(true));
    thinking
        .entry("thinkingLevel")
        .or_insert_with(|| json!(antigravity_thinking_level(model)));
}

fn merge_same_role(contents: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(contents.len());
    for content in contents {
        let role = content
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let Some(last) = out.last_mut() else {
            out.push(content);
            continue;
        };
        let last_role = last.get("role").and_then(Value::as_str).unwrap_or("user");
        if last_role == role {
            if let (Some(parts), Some(existing)) = (
                content.get("parts").and_then(Value::as_array),
                last.get_mut("parts").and_then(Value::as_array_mut),
            ) {
                existing.extend(parts.iter().cloned());
                continue;
            }
        }
        out.push(content);
    }
    out
}

fn build_body(pivot: &PivotRequest) -> Map<String, Value> {
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for m in pivot.messages() {
        if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in calls {
                let id = tc.get("id").and_then(Value::as_str);
                let name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str);
                if let (Some(id), Some(name)) = (id, name) {
                    tool_names.insert(id.to_string(), name.to_string());
                }
            }
        }
    }

    let mut contents: Vec<Value> = Vec::new();
    let mut system_parts: Vec<Value> = Vec::new();

    for m in pivot.messages() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let text = flatten_text(m.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    system_parts.push(json!({"text": text}));
                }
            }
            "assistant" => {
                let mut parts: Vec<Value> = Vec::new();
                let text = flatten_text(m.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for tc in calls {
                        if let Some(part) = function_call_part(tc) {
                            parts.push(part);
                        }
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            "tool" => {
                if let Some(turn) = function_response_turn(m, &tool_names) {
                    contents.push(turn);
                }
            }
            _ => {
                let parts = user_parts(m);
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }

    contents = merge_same_role(contents);

    if contents.is_empty() {
        contents.push(json!({"role": "user", "parts": [{"text": ""}]}));
    }

    let mut out = Map::new();
    out.insert("contents".into(), Value::Array(contents));
    if !system_parts.is_empty() {
        out.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }
    if let Some(decls) = function_declarations(pivot) {
        out.insert("tools".into(), json!([{"functionDeclarations": decls}]));
        if let Some(config) = tool_config(pivot) {
            out.insert("toolConfig".into(), config);
        }
    }
    if let Some(gen) = generation_config(pivot) {
        out.insert("generationConfig".into(), gen);
    }
    out
}

fn function_call_part(tc: &Value) -> Option<Value> {
    let func = tc.get("function")?;
    let name = func.get("name").and_then(Value::as_str)?;
    if name.is_empty() {
        return None;
    }
    let mut call = Map::new();
    call.insert("name".into(), json!(name));
    let raw = func.get("arguments").and_then(Value::as_str).unwrap_or("");
    if !raw.trim().is_empty() {
        match serde_json::from_str::<Value>(raw) {
            Ok(v @ Value::Object(_)) => {
                call.insert("args".into(), v);
            }
            _ => {
                call.insert("args".into(), json!({}));
            }
        }
    }
    let signature = tc
        .get("id")
        .and_then(Value::as_str)
        .and_then(thought::signature)
        .unwrap_or_else(|| thought::UNKNOWN_SIGNATURE.to_string());
    Some(json!({
        "functionCall": call,
        "thoughtSignature": signature,
    }))
}

fn function_response_turn(m: &Value, tool_names: &HashMap<String, String>) -> Option<Value> {
    let call_id = m.get("tool_call_id").and_then(Value::as_str)?;
    if call_id.is_empty() {
        return None;
    }
    let name = tool_names
        .get(call_id)
        .map(String::as_str)
        .unwrap_or(call_id);
    let text = flatten_text(m.get("content").unwrap_or(&Value::Null));
    Some(json!({
        "role": "user",
        "parts": [{"functionResponse": {"name": name, "response": response_value(&text)}}]
    }))
}

fn response_value(text: &str) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(v @ Value::Object(_)) => v,
        Ok(v) => json!({"result": v}),
        Err(_) => json!({"result": text}),
    }
}

fn user_parts(m: &Value) -> Vec<Value> {
    let mut parts = Vec::new();
    match m.get("content") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            if !s.is_empty() {
                parts.push(json!({"text": s}));
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = item.get("text").and_then(Value::as_str).unwrap_or("");
                        if !t.is_empty() {
                            parts.push(json!({"text": t}));
                        }
                    }
                    Some("image_url") => {
                        if let Some(p) = image_part(item) {
                            parts.push(p);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(other) => {
            let t = flatten_text(other);
            if !t.is_empty() {
                parts.push(json!({"text": t}));
            }
        }
    }
    parts
}

fn image_part(item: &Value) -> Option<Value> {
    let url = match item.get("image_url") {
        Some(Value::String(s)) => s.as_str(),
        Some(obj) => obj.get("url").and_then(Value::as_str)?,
        None => return None,
    };
    if url.starts_with("data:") {
        let (mime, data) = data_url(url)?;
        return Some(json!({"inlineData": {"mimeType": mime, "data": data}}));
    }
    Some(json!({"fileData": {"mimeType": mime_from_url(url), "fileUri": url}}))
}

fn data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    let mime = header.split(';').next().unwrap_or("");
    if mime.is_empty() || payload.is_empty() || !header.contains("base64") {
        return None;
    }
    Some((mime, payload))
}

fn mime_from_url(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let ext = match path.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    };
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        _ => "application/octet-stream",
    }
}

const GEMINI_SCHEMA_KEYS: &[&str] = &[
    "type",
    "format",
    "description",
    "nullable",
    "enum",
    "items",
    "properties",
    "required",
    "maxItems",
    "minItems",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "pattern",
    "anyOf",
    "propertyOrdering",
];

fn gemini_schema(schema: &Value) -> Option<Value> {
    gemini_schema_at(schema, 0)
}

fn gemini_schema_at(schema: &Value, depth: usize) -> Option<Value> {
    if depth > 24 {
        return None;
    }
    let object = schema.as_object()?;
    let mut out = Map::new();

    for (key, value) in object {
        match key.as_str() {
            "type" => {
                let (kind, nullable) = gemini_type(value);
                if let Some(kind) = kind {
                    out.insert("type".into(), json!(kind));
                }
                if nullable {
                    out.insert("nullable".into(), json!(true));
                }
            }
            "enum" => {
                let Some(values) = value.as_array() else {
                    continue;
                };
                let rendered: Vec<Value> = values.iter().map(enum_text).collect();
                if !rendered.is_empty() {
                    out.insert("enum".into(), Value::Array(rendered));
                }
            }
            "const" => {
                out.insert("enum".into(), json!([enum_text(value)]));
            }
            "properties" => {
                let Some(map) = value.as_object() else {
                    continue;
                };
                let mut props = Map::new();
                for (name, child) in map {
                    let child = gemini_schema_at(child, depth + 1).unwrap_or_else(|| json!({}));
                    props.insert(name.clone(), child);
                }
                out.insert("properties".into(), Value::Object(props));
            }
            "items" => {
                if let Some(child) = gemini_schema_at(value, depth + 1) {
                    out.insert("items".into(), child);
                }
            }
            "anyOf" => {
                let Some(variants) = value.as_array() else {
                    continue;
                };
                let kept: Vec<Value> = variants
                    .iter()
                    .filter_map(|child| gemini_schema_at(child, depth + 1))
                    .collect();
                if !kept.is_empty() {
                    out.insert("anyOf".into(), Value::Array(kept));
                }
            }
            "required" => {
                let Some(names) = value.as_array() else {
                    continue;
                };
                let declared: Vec<Value> = names
                    .iter()
                    .filter(|name| {
                        name.as_str().is_some_and(|n| {
                            object.get("properties").and_then(|p| p.get(n)).is_some()
                        })
                    })
                    .cloned()
                    .collect();
                if !declared.is_empty() {
                    out.insert("required".into(), Value::Array(declared));
                }
            }
            other if GEMINI_SCHEMA_KEYS.contains(&other) => {
                out.insert(other.to_owned(), value.clone());
            }
            _ => {}
        }
    }

    if out.contains_key("enum") {
        out.insert("type".into(), json!("STRING"));
    }

    Some(Value::Object(out))
}

fn gemini_type(value: &Value) -> (Option<String>, bool) {
    if let Some(raw) = value.as_str() {
        return (Some(raw.to_owned()), false);
    }
    if let Some(list) = value.as_array() {
        let nullable = list.iter().any(|entry| entry.as_str() == Some("null"));
        let kind = list
            .iter()
            .filter_map(Value::as_str)
            .find(|raw| *raw != "null")
            .map(str::to_owned);
        return (kind, nullable);
    }
    (None, false)
}

fn enum_text(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(text),
        other => json!(other.to_string()),
    }
}

fn function_declarations(pivot: &PivotRequest) -> Option<Value> {
    let mut decls: Vec<Value> = Vec::new();
    for tool in pivot.tools() {
        if tool
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function")
            != "function"
        {
            continue;
        }
        let func = match tool.get("function") {
            Some(f) => f,
            None => continue,
        };
        let name = match func.get("name").and_then(Value::as_str) {
            Some(n) if !n.is_empty() => n,
            _ => continue,
        };
        let mut decl = Map::new();
        decl.insert("name".into(), json!(name));
        if let Some(d) = func.get("description").and_then(Value::as_str) {
            if !d.is_empty() {
                decl.insert("description".into(), json!(d));
            }
        }
        if let Some(params) = func.get("parameters") {
            if let Some(sanitized) = gemini_schema(params) {
                decl.insert("parameters".into(), sanitized);
            }
        }
        decls.push(Value::Object(decl));
    }
    if decls.is_empty() {
        None
    } else {
        Some(Value::Array(decls))
    }
}

fn tool_config(pivot: &PivotRequest) -> Option<Value> {
    let choice = pivot.value.get("tool_choice")?;
    if choice.is_null() {
        return None;
    }
    let mut fcc = Map::new();
    match choice {
        Value::String(s) => match s.as_str() {
            "none" => {
                fcc.insert("mode".into(), json!("NONE"));
            }
            "required" => {
                fcc.insert("mode".into(), json!("ANY"));
            }
            _ => {
                fcc.insert("mode".into(), json!("AUTO"));
            }
        },
        Value::Object(o) => match o.get("type").and_then(Value::as_str) {
            Some("none") => {
                fcc.insert("mode".into(), json!("NONE"));
            }
            Some("any") | Some("required") => {
                fcc.insert("mode".into(), json!("ANY"));
            }
            Some("function") => {
                fcc.insert("mode".into(), json!("ANY"));
                if let Some(name) = o
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    if !name.is_empty() {
                        fcc.insert("allowedFunctionNames".into(), json!([name]));
                    }
                }
            }
            _ => {
                fcc.insert("mode".into(), json!("AUTO"));
            }
        },
        _ => {
            fcc.insert("mode".into(), json!("AUTO"));
        }
    }
    Some(json!({"functionCallingConfig": Value::Object(fcc)}))
}

fn generation_config(pivot: &PivotRequest) -> Option<Value> {
    let v = &pivot.value;
    let mut cfg = Map::new();
    if let Some(t) = v.get("temperature").filter(|t| t.is_number()) {
        cfg.insert("temperature".into(), t.clone());
    }
    if let Some(p) = v.get("top_p").or(v.get("topP")).filter(|p| p.is_number()) {
        cfg.insert("topP".into(), p.clone());
    }
    if let Some(m) = v
        .get("max_tokens")
        .or(v.get("max_completion_tokens"))
        .filter(|m| m.is_u64())
    {
        cfg.insert("maxOutputTokens".into(), m.clone());
    }
    if let Some(stop) = v.get("stop") {
        let seqs: Vec<Value> = match stop {
            Value::String(s) if !s.is_empty() => vec![json!(s)],
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| json!(s))
                .collect(),
            _ => Vec::new(),
        };
        if !seqs.is_empty() {
            cfg.insert("stopSequences".into(), Value::Array(seqs));
        }
    }
    if cfg.is_empty() {
        None
    } else {
        Some(Value::Object(cfg))
    }
}

fn field<'a>(v: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    if camel == snake {
        v.get(camel)
    } else {
        v.get(camel).or_else(|| v.get(snake))
    }
}

fn field_str<'a>(v: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    field(v, camel, snake).and_then(Value::as_str)
}

fn field_u64(v: &Value, camel: &str, snake: &str) -> Option<u64> {
    field(v, camel, snake).and_then(Value::as_u64)
}

fn unwrap_envelope(v: &Value) -> &Value {
    if let Some(inner) = v.get("response").filter(|i| i.is_object()) {
        if field(inner, "candidates", "candidates").is_some()
            || field(inner, "usageMetadata", "usage_metadata").is_some()
        {
            return inner;
        }
    }
    v
}

fn map_finish_reason(reason: Option<&str>, has_function_call: bool) -> Value {
    match reason {
        Some(
            "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" | "IMAGE_SAFETY",
        ) => json!("content_filter"),
        Some("STOP") => {
            if has_function_call {
                json!("tool_calls")
            } else {
                json!("stop")
            }
        }
        Some("MAX_TOKENS") => json!("length"),
        Some(other) => {
            if has_function_call {
                json!("tool_calls")
            } else {
                json!(other.to_ascii_lowercase())
            }
        }
        None => {
            if has_function_call {
                json!("tool_calls")
            } else {
                json!("stop")
            }
        }
    }
}

pub fn to_pivot_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes> {
    let v: Value = serde_json::from_slice(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "google",
        detail: e.to_string(),
    })?;
    let v = unwrap_envelope(&v);

    let pivot = google_response_to_pivot(ctx, v);
    let out = match ctx.client_dialect {
        Dialect::Anthropic => pivot_response_to_anthropic(&pivot)?,
        _ => pivot,
    };

    serde_json::to_vec(&out)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "google",
            detail: e.to_string(),
        })
}

fn google_response_to_pivot(ctx: &TranslateCtx<'_>, v: &Value) -> Value {
    let candidate = field(v, "candidates", "candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first());

    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    if let Some(parts) = candidate
        .and_then(|c| field(c, "content", "content"))
        .and_then(|content| field(content, "parts", "parts"))
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(call) = field(part, "functionCall", "function_call") {
                if let Some(name) = field_str(call, "name", "name").filter(|n| !n.is_empty()) {
                    let arguments = match field(call, "args", "args") {
                        Some(a) if a.is_object() || a.is_array() => a.to_string(),
                        Some(_) => "{}".to_string(),
                        None => "{}".to_string(),
                    };
                    let id = thought::mint_call_id();
                    if let Some(signature) =
                        field_str(part, "thoughtSignature", "thought_signature")
                    {
                        thought::remember(&id, signature);
                    }
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments},
                    }));
                }
                continue;
            }
            let is_thought = field(part, "thought", "thought")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(t) = field_str(part, "text", "text").filter(|t| !t.is_empty()) {
                if is_thought {
                    reasoning.push_str(t);
                } else {
                    text.push_str(t);
                }
            }
        }
    }

    let has_call = !tool_calls.is_empty();
    let finish_reason = match candidate {
        Some(_) => map_finish_reason(
            field_str(
                candidate.unwrap_or(&Value::Null),
                "finishReason",
                "finish_reason",
            ),
            has_call,
        ),
        None => {
            let blocked = field(v, "promptFeedback", "prompt_feedback")
                .and_then(|f| field_str(f, "blockReason", "block_reason"));
            match blocked {
                Some(_) => json!("content_filter"),
                None => Value::Null,
            }
        }
    };

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(reasoning));
    }
    if text.is_empty() && tool_calls.is_empty() {
        message.insert("content".into(), json!(""));
    } else if text.is_empty() {
        message.insert("content".into(), Value::Null);
    } else {
        message.insert("content".into(), json!(text));
    }
    if has_call {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }

    json!({
        "id": format!("chatcmpl-{}", mr_core::ids::new_id()),
        "object": "chat.completion",
        "created": mr_core::ids::now_millis() / 1000,
        "model": ctx.upstream_model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
        "usage": usage_value(v),
    })
}

fn usage_value(v: &Value) -> Value {
    let u = match field(v, "usageMetadata", "usage_metadata") {
        Some(u) => u,
        None => {
            return json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0});
        }
    };
    let prompt = field_u64(u, "promptTokenCount", "prompt_token_count").unwrap_or(0);
    let candidates = field_u64(u, "candidatesTokenCount", "candidates_token_count").unwrap_or(0);
    let thoughts = field_u64(u, "thoughtsTokenCount", "thoughts_token_count").unwrap_or(0);
    let completion = candidates + thoughts;
    let total = field_u64(u, "totalTokenCount", "total_token_count").unwrap_or(prompt + completion);
    let mut usage = Map::new();
    usage.insert("prompt_tokens".into(), json!(prompt));
    usage.insert("completion_tokens".into(), json!(completion));
    usage.insert("total_tokens".into(), json!(total));
    if thoughts > 0 {
        usage.insert(
            "completion_tokens_details".into(),
            json!({"reasoning_tokens": thoughts}),
        );
    }
    if let Some(cached) = field_u64(u, "cachedContentTokenCount", "cached_content_token_count") {
        usage.insert(
            "prompt_tokens_details".into(),
            json!({"cached_tokens": cached}),
        );
    }
    Value::Object(usage)
}

pub fn sse_to_pivot_for(
    ctx: &TranslateCtx<'_>,
    data: &str,
    state: &mut GoogleStreamState,
) -> Result<Vec<String>> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == crate::SSE_DONE {
        return Ok(Vec::new());
    }
    let v: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    for item in items_of(&v) {
        if state.done {
            break;
        }
        translate_stream_item(ctx, unwrap_envelope(item), state, &mut out)?;
    }
    Ok(out)
}

pub fn finish_stream_for(
    ctx: &TranslateCtx<'_>,
    state: &mut GoogleStreamState,
) -> Result<Vec<String>> {
    if state.done {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    translate_stream_item(
        ctx,
        &json!({"candidates": [{"finishReason": "STOP"}]}),
        state,
        &mut out,
    )?;
    Ok(out)
}
fn items_of(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(a) => a.iter().collect(),
        other => vec![other],
    }
}
fn translate_stream_item(
    ctx: &TranslateCtx<'_>,
    v: &Value,
    state: &mut GoogleStreamState,
    out: &mut Vec<String>,
) -> Result<()> {
    if state.id.is_empty() {
        state.id = format!("chatcmpl-{}", mr_core::ids::new_id());
        state.model = ctx.upstream_model.to_string();
    }

    if let Some(u) = field(v, "usageMetadata", "usage_metadata") {
        if let Some(p) = field_u64(u, "promptTokenCount", "prompt_token_count") {
            state.prompt_tokens = p;
            state.usage_seen = true;
        }
        if let Some(c) = field_u64(u, "candidatesTokenCount", "candidates_token_count") {
            state.completion_tokens = c;
            state.usage_seen = true;
        }
        if let Some(t) = field_u64(u, "totalTokenCount", "total_token_count") {
            state.total_tokens = t;
            state.usage_seen = true;
        }
        if let Some(t) = field_u64(u, "thoughtsTokenCount", "thoughts_token_count") {
            state.thoughts_tokens = t;
            state.usage_seen = true;
        }
        if let Some(c) = field_u64(u, "cachedContentTokenCount", "cached_content_token_count") {
            state.cached_tokens = Some(c);
        }
    }

    let candidate = field(v, "candidates", "candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first());

    let mut chunks: Vec<Value> = Vec::new();

    if let Some(parts) = candidate
        .and_then(|c| field(c, "content", "content"))
        .and_then(|content| field(content, "parts", "parts"))
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(call) = field(part, "functionCall", "function_call") {
                if let Some(name) = field_str(call, "name", "name").filter(|n| !n.is_empty()) {
                    push_role_chunk(state, &mut chunks);
                    state.saw_tool_call = true;
                    let index = state.next_tool_index;
                    state.next_tool_index += 1;
                    let arguments = match field(call, "args", "args") {
                        Some(a) if a.is_object() || a.is_array() => a.to_string(),
                        _ => "{}".to_string(),
                    };
                    let id = thought::mint_call_id();
                    if let Some(signature) =
                        field_str(part, "thoughtSignature", "thought_signature")
                    {
                        thought::remember(&id, signature);
                    }
                    chunks.push(stream_chunk(
                        state,
                        json!({
                            "tool_calls": [{
                                "index": index,
                                "id": id,
                                "type": "function",
                                "function": {"name": name, "arguments": arguments},
                            }]
                        }),
                    ));
                }
                continue;
            }
            let is_thought = field(part, "thought", "thought")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(t) = field_str(part, "text", "text").filter(|t| !t.is_empty()) {
                push_role_chunk(state, &mut chunks);
                let delta = if is_thought {
                    json!({"reasoning_content": t})
                } else {
                    json!({"content": t})
                };
                chunks.push(stream_chunk(state, delta));
            }
        }
    }

    let reason = candidate.and_then(|c| field_str(c, "finishReason", "finish_reason"));
    let blocked = field(v, "promptFeedback", "prompt_feedback")
        .and_then(|f| field_str(f, "blockReason", "block_reason"));
    let terminal = reason.is_some() || (candidate.is_none() && blocked.is_some());

    if terminal {
        push_role_chunk(state, &mut chunks);
        let finish = if candidate.is_some() {
            map_finish_reason(reason, state.saw_tool_call)
        } else {
            json!("content_filter")
        };
        let mut done_chunk = json!({
            "id": state.id,
            "object": "chat.completion.chunk",
            "created": mr_core::ids::now_millis() / 1000,
            "model": state.model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
        });
        if state.usage_seen {
            done_chunk["usage"] = stream_usage(state);
        }
        chunks.push(done_chunk);
        state.done = true;
    }

    for c in &chunks {
        let body = c.to_string();
        match ctx.client_dialect {
            Dialect::Anthropic => out.extend(crate::openai::translate_chunk_for(
                state.anthropic.get_or_insert_with(|| {
                    crate::openai::AnthropicStreamState::new(ctx.upstream_model)
                }),
                ctx,
                &body,
            )?),
            _ => out.push(sse::data_frame(&body)),
        }
    }

    if terminal {
        match ctx.client_dialect {
            Dialect::Anthropic => out.extend(crate::openai::translate_chunk_for(
                state.anthropic.get_or_insert_with(|| {
                    crate::openai::AnthropicStreamState::new(ctx.upstream_model)
                }),
                ctx,
                crate::SSE_DONE,
            )?),
            _ => out.push(format!("data: {}\n\n", crate::SSE_DONE)),
        }
    }
    Ok(())
}

fn stream_chunk(state: &GoogleStreamState, delta: Value) -> Value {
    json!({
        "id": state.id,
        "object": "chat.completion.chunk",
        "created": mr_core::ids::now_millis() / 1000,
        "model": state.model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": Value::Null}]
    })
}

fn push_role_chunk(state: &mut GoogleStreamState, chunks: &mut Vec<Value>) {
    if state.role_sent {
        return;
    }
    state.role_sent = true;
    chunks.push(stream_chunk(
        state,
        json!({"role": "assistant", "content": ""}),
    ));
}

fn stream_usage(state: &GoogleStreamState) -> Value {
    let mut usage = Map::new();
    usage.insert("prompt_tokens".into(), json!(state.prompt_tokens));
    let completion = state.completion_tokens + state.thoughts_tokens;
    usage.insert("completion_tokens".into(), json!(completion));
    let total = if state.total_tokens == 0 {
        state.prompt_tokens + completion
    } else {
        state.total_tokens
    };
    usage.insert("total_tokens".into(), json!(total));
    if state.thoughts_tokens > 0 {
        usage.insert(
            "completion_tokens_details".into(),
            json!({"reasoning_tokens": state.thoughts_tokens}),
        );
    }
    if let Some(cached) = state.cached_tokens {
        usage.insert(
            "prompt_tokens_details".into(),
            json!({"cached_tokens": cached}),
        );
    }
    Value::Object(usage)
}

#[derive(Debug, Default)]
pub struct GoogleStreamState {
    pub id: String,
    pub model: String,
    pub role_sent: bool,
    pub next_tool_index: u64,
    pub saw_tool_call: bool,
    pub usage_seen: bool,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub thoughts_tokens: u64,
    pub done: bool,
    pub anthropic: Option<crate::openai::AnthropicStreamState>,
}
