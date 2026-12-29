use bytes::Bytes;
use mr_core::quota::claude::CLAUDE_CODE_VERSION;
use serde_json::{json, Map, Value};

use crate::{anthropic, Result, TranslateCtx, TranslateError, TranslatedRequest};

pub const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

pub use mr_core::published::claude::{ANTHROPIC_BETA, ANTHROPIC_VERSION, APP, APP_HEADER};

pub fn user_agent() -> String {
    format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)")
}

fn parse_object(body: &[u8]) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: e.to_string(),
        })?;
    if !value.is_object() {
        return Err(TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: "the request body is not a JSON object".to_owned(),
        });
    }
    Ok(value)
}

fn encode_value(value: &Value) -> Result<Bytes> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: format!("the request body could not be re-encoded: {e}"),
        })
}

fn apply_identity(object: &mut Map<String, Value>) -> Result<()> {
    let identity_block = json!({"type": "text", "text": IDENTITY});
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
                Value::Array(vec![identity_block, json!({"type": "text", "text": text})]),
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
    Ok(())
}

fn apply_sanitize(object: &mut Map<String, Value>) {
    if let Some(Value::Object(thinking)) = object.get_mut("thinking") {
        if thinking.get("type").and_then(Value::as_str) == Some("adaptive") {
            thinking.remove("budget_tokens");
            thinking.remove("max_tokens");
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
}

pub fn with_identity(body: &[u8]) -> Result<Bytes> {
    let mut value = parse_object(body)?;
    apply_identity(value.as_object_mut().unwrap())?;
    encode_value(&value)
}

pub fn sanitize_cli_extensions(body: &[u8]) -> Result<Bytes> {
    let mut value = parse_object(body)?;
    apply_sanitize(value.as_object_mut().unwrap());
    encode_value(&value)
}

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

fn is_adaptive_thinking_only(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    let parts: Vec<&str> = id.split('-').collect();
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

pub fn steer_adaptive_effort(body: &[u8], model: &str, level: Option<&str>) -> Result<Bytes> {
    if !is_adaptive_thinking_only(model) {
        return Ok(Bytes::copy_from_slice(body));
    }
    let Some(effort) = level.and_then(effort_name) else {
        return Ok(Bytes::copy_from_slice(body));
    };
    let mut value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "anthropic",
            detail: e.to_string(),
        })?;
    let Some(object) = value.as_object_mut() else {
        return Ok(Bytes::copy_from_slice(body));
    };

    let client_steered = object
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .is_some()
        || object
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            == Some("disabled");
    if client_steered {
        return Ok(Bytes::copy_from_slice(body));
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

    encode_value(&value)
}

fn rewrite_cli_body(body: &[u8]) -> Result<Bytes> {
    let mut value = parse_object(body)?;
    let object = value.as_object_mut().unwrap();
    apply_identity(object)?;
    apply_sanitize(object);
    encode_value(&value)
}

pub fn from_anthropic_request(_ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    Ok(TranslatedRequest::json(rewrite_cli_body(body)?))
}

pub fn from_openai_request(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<TranslatedRequest> {
    let translated = anthropic::from_openai_request(ctx, body)?;
    Ok(TranslatedRequest {
        body: rewrite_cli_body(&translated.body)?,
        ..translated
    })
}
