use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{TranslateCtx, TranslateError, SSE_DONE};

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub const STREAM_TIMEOUT_MS: u64 = 300_000;

pub const KV_GRACE_MS: u64 = 2_000;

pub const RUN_PATH: &str = "/agent.v1.AgentService/Run";

pub const RUN_SSE_PATH: &str = "/agent.v1.AgentService/RunSSE";

pub const BIDI_APPEND_PATH: &str = "/aiserver.v1.BidiService/BidiAppend";

pub const BACKEND_ORIGIN: &str = "https://api2.cursor.sh";

pub const CONNECT_PROTOCOL_VERSION: &str = "1";

pub const CONNECT_USER_AGENT: &str = "connect-es/1.6.1";

pub const PINNED_CLIENT_VERSION: &str = "cli-2026.07.08-0c04a8a";

pub const CLIENT_VERSION_ENV: &str = "CURSOR_AGENT_CLI_VERSION";

const FLAG_GZIP: u8 = 0x01;
const FLAG_END_STREAM: u8 = 0x02;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CursorError {
    #[error("cursor frame declares {declared} bytes; the cap is {cap}")]
    FrameTooLarge {
        declared: usize,
        cap: usize,
    },

    #[error("cursor frame is not valid gzip")]
    Gzip,

    #[error("malformed cursor protobuf: {0}")]
    Protobuf(&'static str),

    #[error(
        "cursor asked this transport to execute protobuf field {field} of ExecServerMessage, which \
         a text-only transport cannot answer; the turn would stall here"
    )]
    UnanswerableExec {
        field: u32,
    },

    #[error("cursor reported an error: {0}")]
    Server(String),

    #[error("refusing to send cursor header {0}: the value is empty or would forge a new header")]
    Header(&'static str),
}

impl From<CursorError> for TranslateError {
    fn from(e: CursorError) -> Self {
        TranslateError::MalformedResponse {
            dialect: "cursor",
            detail: e.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub payload: Vec<u8>,
    pub trailer: bool,
}

pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn encode_gzip_frame(payload: &[u8]) -> Result<Vec<u8>, CursorError> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).map_err(|_| CursorError::Gzip)?;
    let compressed = encoder.finish().map_err(|_| CursorError::Gzip)?;
    let mut out = Vec::with_capacity(5 + compressed.len());
    out.push(FLAG_GZIP);
    out.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn bidi_request_id(request_id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + request_id.len());
    pb::put_str(&mut out, 1, request_id);
    out
}

pub fn bidi_request_body(request_id: &str) -> Vec<u8> {
    encode_frame(&bidi_request_id(request_id))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

pub fn bidi_append_request(request_id: &str, append_seqno: u32, data: &[u8]) -> Vec<u8> {
    let id = bidi_request_id(request_id);
    let mut out = Vec::with_capacity(16 + id.len() + 2 * data.len());
    pb::put_str(&mut out, 1, &hex(data));
    pb::put_bytes(&mut out, 2, &id);
    pb::put_uint(&mut out, 3, u64::from(append_seqno));
    out
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    poisoned: Option<CursorError>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, CursorError> {
        if let Some(e) = &self.poisoned {
            return Err(e.clone());
        }
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        loop {
            if self.buf.len() < 5 {
                break;
            }
            let flags = match self.buf.first() {
                Some(f) => *f,
                None => break,
            };
            let mut len_bytes = [0u8; 4];
            len_bytes.copy_from_slice(&self.buf[1..5]);
            let declared = u32::from_be_bytes(len_bytes) as usize;
            if declared > MAX_FRAME_BYTES {
                let e = CursorError::FrameTooLarge {
                    declared,
                    cap: MAX_FRAME_BYTES,
                };
                self.poisoned = Some(e.clone());
                self.buf = Vec::new();
                return Err(e);
            }
            if self.buf.len() < 5 + declared {
                break;
            }
            let payload = self.buf[5..5 + declared].to_vec();
            self.buf.drain(..5 + declared);
            let payload = if flags & FLAG_GZIP != 0 {
                gunzip(&payload)?
            } else {
                payload
            };
            frames.push(Frame {
                payload,
                trailer: flags & FLAG_END_STREAM != 0,
            });
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<(), CursorError> {
        if let Some(e) = &self.poisoned {
            return Err(e.clone());
        }
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(CursorError::Protobuf("truncated frame at end of stream"))
        }
    }
}

fn gunzip(payload: &[u8]) -> Result<Vec<u8>, CursorError> {
    use std::io::Read as _;
    let mut decoder = flate2::read::GzDecoder::new(payload);
    let mut out = Vec::new();
    let limit = MAX_FRAME_BYTES as u64 + 1;
    decoder
        .by_ref()
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|_| CursorError::Gzip)?;
    if out.len() > MAX_FRAME_BYTES {
        return Err(CursorError::FrameTooLarge {
            declared: out.len(),
            cap: MAX_FRAME_BYTES,
        });
    }
    Ok(out)
}

pub mod pb {
    use super::CursorError;

    pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    pub fn put_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
        put_varint(out, (u64::from(field) << 3) | u64::from(wire));
    }

    pub fn put_uint(out: &mut Vec<u8>, field: u32, value: u64) {
        put_tag(out, field, 0);
        put_varint(out, value);
    }

    pub fn put_bool(out: &mut Vec<u8>, field: u32, value: bool) {
        put_uint(out, field, u64::from(value));
    }

    pub fn put_bytes(out: &mut Vec<u8>, field: u32, value: &[u8]) {
        put_tag(out, field, 2);
        put_varint(out, value.len() as u64);
        out.extend_from_slice(value);
    }

    pub fn put_str(out: &mut Vec<u8>, field: u32, value: &str) {
        put_bytes(out, field, value.as_bytes());
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Value<'a> {
        Varint(u64),
        Fixed64(&'a [u8]),
        Bytes(&'a [u8]),
        Fixed32(&'a [u8]),
    }

    impl<'a> Value<'a> {
        pub fn bytes(self) -> Option<&'a [u8]> {
            match self {
                Self::Bytes(b) => Some(b),
                _ => None,
            }
        }

        pub fn uint(self) -> Option<u64> {
            match self {
                Self::Varint(v) => Some(v),
                _ => None,
            }
        }

        pub fn str(self) -> Option<&'a str> {
            std::str::from_utf8(self.bytes()?).ok()
        }
    }

    #[derive(Debug, Clone)]
    pub struct Reader<'a> {
        buf: &'a [u8],
        pos: usize,
    }

    impl<'a> Reader<'a> {
        pub fn new(buf: &'a [u8]) -> Self {
            Self { buf, pos: 0 }
        }

        pub fn remaining(&self) -> usize {
            self.buf.len().saturating_sub(self.pos)
        }

        pub fn next_field(&mut self) -> Result<Option<(u32, Value<'a>)>, CursorError> {
            if self.pos >= self.buf.len() {
                return Ok(None);
            }
            let key = self.varint()?;
            let field = key >> 3;
            let wire = (key & 0x07) as u8;
            let field = u32::try_from(field)
                .map_err(|_| CursorError::Protobuf("field number out of range"))?;
            if field == 0 {
                return Err(CursorError::Protobuf("field number zero"));
            }
            let value = match wire {
                0 => Value::Varint(self.varint()?),
                1 => Value::Fixed64(self.take(8)?),
                2 => {
                    let len = self.varint()?;
                    let len = usize::try_from(len)
                        .map_err(|_| CursorError::Protobuf("length out of range"))?;
                    Value::Bytes(self.take(len)?)
                }
                5 => Value::Fixed32(self.take(4)?),
                3 | 4 => return Err(CursorError::Protobuf("group wire type")),
                _ => return Err(CursorError::Protobuf("unknown wire type")),
            };
            Ok(Some((field, value)))
        }

        fn varint(&mut self) -> Result<u64, CursorError> {
            let mut value = 0u64;
            for shift in 0..10u32 {
                let byte = *self
                    .buf
                    .get(self.pos)
                    .ok_or(CursorError::Protobuf("truncated varint"))?;
                self.pos += 1;
                value |= u64::from(byte & 0x7f) << (shift * 7);
                if byte & 0x80 == 0 {
                    return Ok(value);
                }
            }
            Err(CursorError::Protobuf("varint longer than ten bytes"))
        }

        fn take(&mut self, len: usize) -> Result<&'a [u8], CursorError> {
            let end = self
                .pos
                .checked_add(len)
                .ok_or(CursorError::Protobuf("length overflow"))?;
            let slice = self
                .buf
                .get(self.pos..end)
                .ok_or(CursorError::Protobuf("truncated field"))?;
            self.pos = end;
            Ok(slice)
        }
    }

    pub fn message(buf: &[u8], field: u32) -> Result<Option<&[u8]>, CursorError> {
        let mut r = Reader::new(buf);
        while let Some((f, v)) = r.next_field()? {
            if f == field {
                return match v {
                    Value::Bytes(b) => Ok(Some(b)),
                    _ => Err(CursorError::Protobuf("field has the wrong wire type")),
                };
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub schema: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRun {
    pub model: String,
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
    pub tools: Vec<ToolDef>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Conversation {
    system: Option<String>,
    text: String,
    tools: Vec<ToolDef>,
}

pub fn prepare_run(
    ctx: &TranslateCtx<'_>,
    body: &[u8],
    message_id: &str,
) -> Result<PreparedRun, TranslateError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|e| TranslateError::MalformedRequest {
            dialect: "openai",
            detail: e.to_string(),
        })?;
    let conversation = flatten(&value).map_err(flatten_error)?;

    let model = wire_model(ctx.upstream_model);
    let conversation_id = wire_conversation_id(ctx.session_id, &conversation, message_id);
    let payload = client_message(
        1,
        &run_request(&model, &conversation, &conversation_id, message_id),
    );
    Ok(PreparedRun {
        model,
        conversation_id,
        message_id: message_id.to_owned(),
        text: conversation.text,
        tools: conversation.tools,
        payload,
    })
}

fn wire_model(model: &str) -> String {
    if model.is_empty() || model.eq_ignore_ascii_case("auto") {
        "default".to_owned()
    } else {
        model.to_owned()
    }
}

fn tool_definition(tool: &ToolDef) -> Vec<u8> {
    let mut out = Vec::new();
    pb::put_str(&mut out, 1, &tool.name);
    if !tool.description.is_empty() {
        pb::put_str(&mut out, 2, &tool.description);
    }
    pb::put_str(&mut out, 6, &tool.schema);
    out
}

fn mcp_tools(tools: &[ToolDef]) -> Vec<u8> {
    let mut out = Vec::new();
    for tool in tools {
        pb::put_bytes(&mut out, 1, &tool_definition(tool));
    }
    out
}

enum FlattenError {
    Malformed(String),
}

const MAX_PROTO_DEPTH: usize = 32;

fn proto_value(buf: &[u8]) -> Value {
    proto_value_at(buf, 0)
}

fn proto_value_at(buf: &[u8], depth: usize) -> Value {
    if depth >= MAX_PROTO_DEPTH {
        return Value::Null;
    }
    let mut reader = pb::Reader::new(buf);
    while let Ok(Some((field, value))) = reader.next_field() {
        match (field, value) {
            (1, _) => return Value::Null,
            (2, pb::Value::Fixed64(raw)) => {
                let Ok(bytes) = <[u8; 8]>::try_from(raw) else {
                    continue;
                };
                return serde_json::Number::from_f64(f64::from_le_bytes(bytes))
                    .map_or(Value::Null, Value::Number);
            }
            (3, pb::Value::Bytes(bytes)) => {
                return Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
            (4, pb::Value::Varint(value)) => return Value::Bool(value != 0),
            (5, pb::Value::Bytes(bytes)) => return proto_struct_at(bytes, depth + 1),
            (6, pb::Value::Bytes(bytes)) => return proto_list_value_at(bytes, depth + 1),
            _ => {}
        }
    }
    Value::Null
}

fn proto_struct_at(buf: &[u8], depth: usize) -> Value {
    if depth >= MAX_PROTO_DEPTH {
        return Value::Null;
    }
    let mut object = serde_json::Map::new();
    let mut reader = pb::Reader::new(buf);
    while let Ok(Some((field, value))) = reader.next_field() {
        if field != 1 {
            continue;
        }
        let Some(entry) = value.bytes() else {
            continue;
        };
        let mut key = String::new();
        let mut item = Value::Null;
        let mut entry_reader = pb::Reader::new(entry);
        while let Ok(Some((field, value))) = entry_reader.next_field() {
            match field {
                1 => {
                    if let Some(text) = value.str() {
                        key = text.to_owned();
                    }
                }
                2 => {
                    if let Some(bytes) = value.bytes() {
                        item = proto_value_at(bytes, depth + 1);
                    }
                }
                _ => {}
            }
        }
        object.insert(key, item);
    }
    Value::Object(object)
}

fn proto_list_value_at(buf: &[u8], depth: usize) -> Value {
    if depth >= MAX_PROTO_DEPTH {
        return Value::Null;
    }
    let mut items = Vec::new();
    let mut reader = pb::Reader::new(buf);
    while let Ok(Some((field, value))) = reader.next_field() {
        if field != 1 {
            continue;
        }
        if let Some(bytes) = value.bytes() {
            items.push(proto_value_at(bytes, depth + 1));
        }
    }
    Value::Array(items)
}

fn mcp_argument_entry(entry: &[u8], map: &mut serde_json::Map<String, Value>) {
    let mut key: Option<String> = None;
    let mut val = Value::Null;
    let mut reader = pb::Reader::new(entry);
    while let Ok(Some((field, value))) = reader.next_field() {
        match field {
            1 => key = value.str().map(str::to_owned),
            2 => {
                if let Some(bytes) = value.bytes() {
                    val = proto_value(bytes);
                }
            }
            _ => {}
        }
    }
    if let Some(key) = key {
        map.insert(key, val);
    }
}

fn mcp_call(tool_call: &[u8]) -> Option<(String, String, String)> {
    let mut reader = pb::Reader::new(tool_call);
    while let Ok(Some((field, value))) = reader.next_field() {
        if field != 15 {
            continue;
        }
        let pb::Value::Bytes(mcp_tool_call) = value else {
            continue;
        };
        let mut name = String::new();
        let mut args_map = serde_json::Map::new();
        let mut has_args = false;
        let mut id = String::new();
        let mut inner = pb::Reader::new(mcp_tool_call);
        while let Ok(Some((field, value))) = inner.next_field() {
            let pb::Value::Bytes(bytes) = value else {
                continue;
            };
            if field != 1 {
                continue;
            }
            let mut args = pb::Reader::new(bytes);
            while let Ok(Some((field, value))) = args.next_field() {
                match field {
                    1 => {
                        if let Some(text) = value.str() {
                            name = text.to_owned();
                        }
                    }
                    2 => {
                        if let Some(entry) = value.bytes() {
                            has_args = true;
                            mcp_argument_entry(entry, &mut args_map);
                        }
                    }
                    3 => {
                        if let Some(text) = value.str() {
                            id = text.to_owned();
                        }
                    }
                    _ => {}
                }
            }
        }
        if name.is_empty() {
            return None;
        }
        let arguments = if has_args {
            Some(Value::Object(args_map).to_string())
        } else {
            None
        };
        let arguments = arguments.unwrap_or_else(|| "{}".to_owned());
        return Some((name, id, arguments));
    }
    None
}

fn parse_tools(value: &Value) -> Vec<ToolDef> {
    let Some(entries) = value.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let mut tools = Vec::new();
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let Some(function) = entry.get("function") else {
            continue;
        };
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let schema = match function.get("parameters") {
            Some(Value::String(schema)) => schema.clone(),
            Some(parameters) => parameters.to_string(),
            None => "{}".to_owned(),
        };
        tools.push(ToolDef {
            name: name.to_owned(),
            description,
            schema,
        });
    }
    tools
}

fn flatten_error(e: FlattenError) -> TranslateError {
    match e {
        FlattenError::Malformed(detail) => TranslateError::MalformedRequest {
            dialect: "openai",
            detail,
        },
    }
}

fn flatten(value: &Value) -> Result<Conversation, FlattenError> {
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| FlattenError::Malformed("`messages` must be an array".to_owned()))?;

    let tools = parse_tools(value);

    let mut system: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut user_texts: Vec<String> = Vec::new();
    let mut user_messages = 0usize;
    let mut turns = 0usize;

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| FlattenError::Malformed("every message needs a `role`".to_owned()))?;
        match role {
            "system" | "developer" => {
                let text = content_text(message)?;
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "user" => {
                turns += 1;
                user_messages += 1;
                let text = content_text(message)?;
                user_texts.push(text.clone());
                lines.push(format!("User: {text}"));
            }
            "assistant" => {
                turns += 1;
                let text = content_text(message)?;
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        lines.push(format_tool_call(call));
                    }
                }
                if !text.is_empty() {
                    lines.push(format!("Assistant: {text}"));
                }
            }
            "tool" => {
                turns += 1;
                let id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                lines.push(format!("Tool result ({id}): {}", content_text(message)?));
            }
            "function" => {
                turns += 1;
                let name = message
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                lines.push(format!(
                    "Function result ({name}): {}",
                    content_text(message)?
                ));
            }
            other => {
                return Err(FlattenError::Malformed(format!(
                    "unsupported message role `{other}`"
                )));
            }
        }
    }

    let text = if turns == 1 && user_messages == 1 {
        user_texts.first().cloned().unwrap_or_default()
    } else {
        lines.join("\n\n")
    };
    if text.is_empty() && system.is_empty() {
        return Err(FlattenError::Malformed(
            "the request contains no text to send".to_owned(),
        ));
    }
    let system = if system.is_empty() {
        None
    } else {
        Some(system.join("\n\n"))
    };
    let text = match &system {
        Some(system) => format!("{system}\n\n{text}"),
        None => text,
    };
    Ok(Conversation {
        system,
        text,
        tools,
    })
}

fn format_tool_call(call: &Value) -> String {
    let name = call
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let id = call.get("id").and_then(Value::as_str).unwrap_or("unknown");
    let arguments = call
        .get("function")
        .and_then(|f| f.get("arguments"))
        .and_then(Value::as_str)
        .unwrap_or("{}");
    format!("Assistant called tool {name} ({id}) with arguments: {arguments}")
}

fn content_text(message: &Value) -> Result<String, FlattenError> {
    match message.get("content") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(parts)) => {
            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str).ok_or_else(|| {
                    FlattenError::Malformed("a content part needs a `type`".to_owned())
                })?;
                match kind {
                    "text" | "input_text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(text.to_owned());
                        }
                    }
                    other => {
                        return Err(FlattenError::Malformed(format!(
                            "the Cursor transport is text-only and cannot carry a `{other}` content \
                             part; remove it or route this model to a multimodal provider"
                        )));
                    }
                }
            }
            Ok(out.join("\n"))
        }
        Some(_) => Err(FlattenError::Malformed(
            "`content` must be a string or an array of parts".to_owned(),
        )),
    }
}

fn wire_conversation_id(
    session_id: Option<&str>,
    conversation: &Conversation,
    message_id: &str,
) -> String {
    match session_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(session) => uuid_from_hash(&format!("cursor-session:{session}")),
        None => {
            let mut hasher = Sha256::new();
            hasher.update(b"cursor-turn:");
            hasher.update(conversation.system.as_deref().unwrap_or("").as_bytes());
            hasher.update(b"\0");
            hasher.update(conversation.text.as_bytes());
            hasher.update(b"\0");
            hasher.update(message_id.as_bytes());
            hex_or_zero(&hasher.finalize(), 16)
        }
    }
}

fn uuid_from_hash(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    hex_or_zero(&digest, 16)
}

fn hex_or_zero(digest: &[u8], take: usize) -> String {
    let mut bytes = [0u8; 16];
    for (slot, byte) in bytes.iter_mut().zip(digest.iter().take(take)) {
        *slot = *byte;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn run_request(
    model: &str,
    conversation: &Conversation,
    conversation_id: &str,
    message_id: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);

    pb::put_bytes(&mut out, 1, &[]);

    let mut user_message = Vec::new();
    pb::put_str(&mut user_message, 1, &conversation.text);
    pb::put_str(&mut user_message, 2, message_id);
    pb::put_bytes(&mut user_message, 3, &[]);
    pb::put_uint(&mut user_message, 4, 1);
    let mut user_message_action = Vec::new();
    pb::put_bytes(&mut user_message_action, 1, &user_message);
    let mut action = Vec::new();
    pb::put_bytes(&mut action, 1, &user_message_action);
    pb::put_bytes(&mut out, 2, &action);

    let mut details = Vec::new();
    pb::put_str(&mut details, 1, model);
    pb::put_str(&mut details, 3, model);
    pb::put_str(&mut details, 4, model);
    pb::put_bytes(&mut out, 3, &details);

    pb::put_bytes(&mut out, 4, &mcp_tools(&conversation.tools));

    pb::put_str(&mut out, 5, conversation_id);

    let mut requested = Vec::new();
    pb::put_str(&mut requested, 1, model);
    pb::put_bytes(&mut out, 9, &requested);

    pb::put_bool(&mut out, 12, false);

    pb::put_str(&mut out, 16, conversation_id);

    out
}

pub fn backend_origin(hint: Option<&str>) -> String {
    hint.and_then(|url| cursor_host_origin(url).ok())
        .unwrap_or_else(|| BACKEND_ORIGIN.to_owned())
}

fn cursor_host_origin(url: &str) -> Result<String, &'static str> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("a base url must use https")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("the base url has no host");
    }
    if authority.contains('@') {
        return Err("a base url must not carry userinfo");
    }
    let lower = authority.to_ascii_lowercase();
    let host = match lower.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => lower.as_str(),
    };
    let allowed = host == "cursor.sh"
        || host.ends_with(".cursor.sh")
        || host == "cursor.com"
        || host.ends_with(".cursor.com");
    if !allowed {
        return Err("a base url must point at a Cursor host");
    }
    Ok(format!("https://{lower}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIdentity {
    pub request_id: String,
    pub traceparent: String,
}

impl RequestIdentity {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_uuid_v4(&self.request_id) {
            return Err("x-request-id");
        }
        if !is_traceparent(&self.traceparent) {
            return Err("traceparent");
        }
        Ok(())
    }
}

pub fn is_uuid_v4(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let ok = match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => *byte == b'4',
            19 => matches!(*byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(),
        };
        if !ok {
            return false;
        }
    }
    true
}

pub fn is_traceparent(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 4 {
        return false;
    }
    if parts[0] != "00" || parts[3] != "01" {
        return false;
    }
    let hex = |part: &str, len: usize| {
        part.len() == len
            && part
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    hex(parts[1], 32) && hex(parts[2], 16)
}

pub fn is_client_version(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("cli-") else {
        return false;
    };
    let Some((date, build)) = rest.split_at_checked(10) else {
        return false;
    };
    let date_bytes = date.as_bytes();
    if date_bytes.len() != 10
        || date_bytes[4] != b'.'
        || date_bytes[7] != b'.'
        || !build.starts_with('-')
    {
        return false;
    }
    if !date_bytes
        .iter()
        .enumerate()
        .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
    {
        return false;
    }
    let build = &build[1..];
    (4..=16).contains(&build.len())
        && build
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn request_headers(
    authorization: &str,
    ghost_mode: bool,
    client_version: &str,
    identity: &RequestIdentity,
) -> Result<Vec<(String, String)>, CursorError> {
    identity.validate().map_err(CursorError::Header)?;
    if authorization.is_empty() || authorization.contains(['\r', '\n']) {
        return Err(CursorError::Header("authorization"));
    }
    let version = if is_client_version(client_version) {
        client_version
    } else {
        PINNED_CLIENT_VERSION
    };
    Ok(vec![
        ("authorization".to_owned(), authorization.to_owned()),
        (
            "content-type".to_owned(),
            "application/connect+proto".to_owned(),
        ),
        (
            "connect-protocol-version".to_owned(),
            CONNECT_PROTOCOL_VERSION.to_owned(),
        ),
        ("connect-accept-encoding".to_owned(), "gzip".to_owned()),
        ("user-agent".to_owned(), CONNECT_USER_AGENT.to_owned()),
        ("x-cursor-client-type".to_owned(), "cli".to_owned()),
        ("x-cursor-client-version".to_owned(), version.to_owned()),
        (
            "x-ghost-mode".to_owned(),
            if ghost_mode { "true" } else { "false" }.to_owned(),
        ),
        ("x-cursor-streaming".to_owned(), "true".to_owned()),
        ("x-request-id".to_owned(), identity.request_id.clone()),
        (
            "x-original-request-id".to_owned(),
            identity.request_id.clone(),
        ),
        (
            "backend-traceparent".to_owned(),
            identity.traceparent.clone(),
        ),
        ("traceparent".to_owned(), identity.traceparent.clone()),
    ])
}

pub fn append_headers(
    authorization: &str,
    ghost_mode: bool,
    client_version: &str,
    identity: &RequestIdentity,
) -> Result<Vec<(String, String)>, CursorError> {
    let mut headers = request_headers(authorization, ghost_mode, client_version, identity)?;
    for (name, value) in &mut headers {
        if name == "content-type" {
            *value = "application/proto".to_owned();
        }
    }
    Ok(headers)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    TurnEnded,
    ServerEnd,
    Timeout,
    KvAfterText,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Effects {
    pub outbound: Vec<Vec<u8>>,
    pub sse: Vec<u8>,
    pub ended: bool,
    pub kv_grace_deadline_ms: Option<u64>,
}

#[derive(Debug)]
pub struct StreamState {
    model: String,
    response_id: String,
    created: u64,
    role_sent: bool,
    text_seen: bool,
    thinking_open: bool,
    ended: bool,
    end_reason: Option<EndReason>,
    usage: Option<Usage>,
    blobs: HashMap<Vec<u8>, Vec<u8>>,
    answered_exec: HashSet<String>,
    answered_queries: HashSet<u64>,
    last_text_at_ms: Option<u64>,
    tool_activity: bool,
    tool_names: HashMap<String, String>,
    tool_index: HashMap<String, u64>,
    next_tool_index: u64,
    claimed_tool_calls: HashSet<String>,
    tools: Vec<ToolDef>,
    composer: bool,
}

impl StreamState {
    pub fn new(model: impl Into<String>, response_id: impl Into<String>, created: u64) -> Self {
        let model = model.into();
        let composer = is_composer_model(&model);
        Self {
            model,
            response_id: response_id.into(),
            created,
            role_sent: false,
            text_seen: false,
            thinking_open: false,
            ended: false,
            end_reason: None,
            usage: None,
            blobs: HashMap::new(),
            answered_exec: HashSet::new(),
            answered_queries: HashSet::new(),
            last_text_at_ms: None,
            tool_activity: false,
            tool_names: HashMap::new(),
            tool_index: HashMap::new(),
            next_tool_index: 0,
            claimed_tool_calls: HashSet::new(),
            tools: Vec::new(),
            composer,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDef>) -> Self {
        self.tools = tools;
        self
    }

    pub fn has_text(&self) -> bool {
        self.text_seen
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    pub fn end_reason(&self) -> Option<EndReason> {
        self.end_reason
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    pub fn on_frame(&mut self, frame: &Frame, at_ms: u64) -> Result<Effects, CursorError> {
        let mut effects = Effects::default();
        if self.ended {
            return Ok(effects);
        }
        if frame.trailer {
            return Ok(self.on_trailer(&frame.payload, at_ms, effects));
        }

        if frame.payload.first() == Some(&b'{') {
            if let Ok(value) = serde_json::from_slice::<Value>(&frame.payload) {
                if let Some(message) = json_error_message(&value) {
                    return Ok(self.on_server_error(&message, effects));
                }
                return Ok(effects);
            }
        }

        let mut reader = pb::Reader::new(&frame.payload);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Bytes(body)) => {
                    self.on_interaction_update(body, at_ms, &mut effects)?
                }
                (2, pb::Value::Bytes(body)) => self.on_exec(body, &mut effects)?,
                (4, pb::Value::Bytes(body)) => self.on_kv(body, at_ms, &mut effects)?,
                (7, pb::Value::Bytes(body)) => self.on_interaction_query(body, &mut effects)?,
                _ => {}
            }
        }
        Ok(effects)
    }

    fn on_trailer(&mut self, payload: &[u8], _at_ms: u64, effects: Effects) -> Effects {
        match serde_json::from_slice::<Value>(payload) {
            Ok(value) => match json_error_message(&value) {
                Some(message) => self.on_server_error(&message, effects),
                None => effects,
            },
            Err(_) => effects,
        }
    }

    fn on_server_error(&mut self, message: &str, mut effects: Effects) -> Effects {
        if self.text_seen {
            let reason = self.stop_reason();
            effects.sse.extend(self.finish(reason));
        } else {
            effects
                .sse
                .extend(self.error_chunk(message, "invalid_request_error"));
            effects.sse.extend(self.done());
        }
        effects.ended = true;
        self.ended = true;
        self.end_reason = Some(EndReason::ServerEnd);
        effects
    }

    pub fn on_server_end(&mut self) -> Effects {
        let mut effects = Effects::default();
        if self.ended {
            return effects;
        }
        let reason = self.stop_reason();
        effects.sse.extend(self.finish(reason));
        effects.ended = true;
        self.ended = true;
        self.end_reason = Some(EndReason::ServerEnd);
        effects
    }

    pub fn on_timeout(&mut self) -> Effects {
        let mut effects = Effects::default();
        if self.ended {
            return effects;
        }
        effects.sse.extend(self.finish("length"));
        effects.ended = true;
        self.ended = true;
        self.end_reason = Some(EndReason::Timeout);
        effects
    }

    pub fn on_transport_error(&mut self, message: &str) -> Effects {
        let mut effects = Effects::default();
        if self.ended {
            return effects;
        }
        effects
            .sse
            .extend(self.error_chunk(message, "upstream_error"));
        effects.sse.extend(self.done());
        effects.ended = true;
        self.ended = true;
        self.end_reason = Some(EndReason::ServerEnd);
        effects
    }

    pub fn on_kv_grace_expired(&mut self) -> Effects {
        let mut effects = Effects::default();
        if self.ended {
            return effects;
        }
        effects.sse.extend(self.finish("stop"));
        effects.ended = true;
        self.ended = true;
        self.end_reason = Some(EndReason::KvAfterText);
        effects
    }

    fn on_interaction_update(
        &mut self,
        body: &[u8],
        at_ms: u64,
        effects: &mut Effects,
    ) -> Result<(), CursorError> {
        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Bytes(delta)) => {
                    let text = pb::message(delta, 1)?
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or_default();
                    if !text.is_empty() {
                        self.ensure_role(effects);
                        self.text_seen = true;
                        self.last_text_at_ms = Some(at_ms);
                        effects.sse.extend(self.content_chunk(text));
                    }
                }
                (4, pb::Value::Bytes(delta)) => {
                    let text = pb::message(delta, 1)?
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or_default();
                    if !text.is_empty() {
                        self.ensure_role(effects);
                        self.thinking_open = true;
                        effects.sse.extend(self.reasoning_chunk(text));
                    }
                }
                (5, _) => self.thinking_open = false,
                (8, _) => {}
                (13, _) => {}
                (2, pb::Value::Bytes(update)) => self.on_tool_call(update, false, effects)?,
                (3, pb::Value::Bytes(update)) => self.on_tool_call(update, true, effects)?,
                (7, pb::Value::Bytes(update)) => self.on_partial_tool_call(update, effects)?,
                (15, _) => {}
                (14, pb::Value::Bytes(ended)) => {
                    self.usage = Some(parse_turn_usage(ended)?);
                    let reason = self.stop_reason();
                    effects.sse.extend(self.finish(reason));
                    effects.ended = true;
                    self.ended = true;
                    self.end_reason = Some(EndReason::TurnEnded);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn on_exec(&mut self, body: &[u8], effects: &mut Effects) -> Result<(), CursorError> {
        let mut id = 0u64;
        let mut exec_id = String::new();
        let mut request_context: Option<&[u8]> = None;
        let mut mcp_args: Option<&[u8]> = None;
        let mut mcp_state: Option<&[u8]> = None;
        let mut unknown: Option<u32> = None;

        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Varint(v)) => id = v,
                (15, pb::Value::Bytes(v)) => {
                    exec_id = std::str::from_utf8(v).unwrap_or_default().to_owned();
                }
                (10, pb::Value::Bytes(v)) => request_context = Some(v),
                (11, pb::Value::Bytes(v)) => mcp_args = Some(v),
                (36, pb::Value::Bytes(v)) => mcp_state = Some(v),
                (other, _) if other != 1 && other != 15 => unknown = Some(other),
                _ => {}
            }
        }

        if let Some(field) = unknown {
            return Err(CursorError::UnanswerableExec { field });
        }

        if request_context.is_some() {
            let key = format!("{id}:{exec_id}:10");
            if self.answered_exec.insert(key) {
                let mut context = Vec::new();
                for tool in &self.tools {
                    pb::put_bytes(&mut context, 7, &tool_definition(tool));
                }
                let mut success = Vec::new();
                pb::put_bytes(&mut success, 1, &context);
                let mut result = Vec::new();
                pb::put_bytes(&mut result, 1, &success);
                let mut exec = Vec::new();
                pb::put_uint(&mut exec, 1, id);
                pb::put_str(&mut exec, 15, &exec_id);
                pb::put_bytes(&mut exec, 10, &result);
                effects.outbound.push(client_message(2, &exec));
            }
        }

        if let Some(args) = mcp_args {
            let key = format!("{id}:{exec_id}:11");
            if self.answered_exec.insert(key) {
                let mut reader = pb::Reader::new(args);
                let mut name = String::new();
                while let Some((field, value)) = reader.next_field()? {
                    if field == 1 {
                        if let pb::Value::Bytes(raw) = value {
                            name = std::str::from_utf8(raw).unwrap_or_default().to_owned();
                        }
                    }
                }
                let mut not_found = Vec::new();
                pb::put_str(&mut not_found, 1, &name);
                let mut result = Vec::new();
                pb::put_bytes(&mut result, 5, &not_found);
                let mut exec = Vec::new();
                pb::put_uint(&mut exec, 1, id);
                pb::put_str(&mut exec, 15, &exec_id);
                pb::put_bytes(&mut exec, 11, &result);
                effects.outbound.push(client_message(2, &exec));
            }
        }

        if mcp_state.is_some() {
            let key = format!("{id}:{exec_id}:36");
            if self.answered_exec.insert(key) {
                let mut exec = Vec::new();
                pb::put_uint(&mut exec, 1, id);
                pb::put_str(&mut exec, 15, &exec_id);
                pb::put_bytes(&mut exec, 36, &[]);
                effects.outbound.push(client_message(2, &exec));
            }
        }
        Ok(())
    }

    fn on_kv(&mut self, body: &[u8], at_ms: u64, effects: &mut Effects) -> Result<(), CursorError> {
        let mut id = 0u64;
        let mut get: Option<&[u8]> = None;
        let mut set: Option<&[u8]> = None;
        let mut metadata: Option<&[u8]> = None;

        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Varint(v)) => id = v,
                (2, pb::Value::Bytes(v)) => get = Some(v),
                (3, pb::Value::Bytes(v)) => set = Some(v),
                (4, pb::Value::Bytes(v)) => metadata = Some(v),
                _ => {}
            }
        }

        if let Some(get) = get {
            let blob_id = pb::message(get, 1)?.unwrap_or_default();
            let data = self.blobs.get(blob_id).cloned().unwrap_or_default();
            let mut result = Vec::new();
            pb::put_bytes(&mut result, 1, &data);
            let mut kv = Vec::new();
            pb::put_uint(&mut kv, 1, id);
            pb::put_bytes(&mut kv, 2, &result);
            if let Some(metadata) = metadata {
                pb::put_bytes(&mut kv, 4, metadata);
            }
            effects.outbound.push(client_message(3, &kv));
        }

        if let Some(set) = set {
            let blob_id = pb::message(set, 1)?.unwrap_or_default().to_vec();
            let data = pb::message(set, 2)?.unwrap_or_default().to_vec();
            self.blobs.insert(blob_id, data);
            let mut kv = Vec::new();
            pb::put_uint(&mut kv, 1, id);
            pb::put_bytes(&mut kv, 3, &[]);
            if let Some(metadata) = metadata {
                pb::put_bytes(&mut kv, 4, metadata);
            }
            effects.outbound.push(client_message(3, &kv));

            if self.composer && self.text_seen && !self.tool_activity {
                effects.kv_grace_deadline_ms = Some(at_ms.saturating_add(KV_GRACE_MS));
            }
        }
        Ok(())
    }

    fn on_interaction_query(
        &mut self,
        body: &[u8],
        effects: &mut Effects,
    ) -> Result<(), CursorError> {
        let mut query_id = 0u64;
        let mut variant = 0u32;
        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Varint(v)) => query_id = v,
                (other, pb::Value::Bytes(_)) => variant = other,
                _ => {}
            }
        }
        if variant == 0 || query_id == 0 {
            return Ok(());
        }
        if !self.answered_queries.insert(query_id) {
            return Ok(());
        }

        let answer_field = match variant {
            2 | 5 | 6 | 9 => variant,
            3 | 4 | 7 => variant,
            _ => return Ok(()),
        };
        let mut response = Vec::new();
        pb::put_uint(&mut response, 1, query_id);
        pb::put_bytes(&mut response, answer_field, &[]);
        effects.outbound.push(client_message(6, &response));
        Ok(())
    }

    fn ensure_role(&mut self, effects: &mut Effects) {
        if self.role_sent {
            return;
        }
        self.role_sent = true;
        effects
            .sse
            .extend(self.chunk(serde_json::json!({"role": "assistant"}), None));
    }

    fn content_chunk(&self, text: &str) -> Vec<u8> {
        self.chunk(serde_json::json!({"content": text}), None)
    }

    fn on_tool_call(
        &mut self,
        body: &[u8],
        completed: bool,
        effects: &mut Effects,
    ) -> Result<(), CursorError> {
        let mut call_id = String::new();
        let mut call = None;
        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Bytes(v)) => {
                    call_id = String::from_utf8_lossy(v).into_owned();
                }
                (2, pb::Value::Bytes(v)) => call = Some(v),
                _ => {}
            }
        }
        if call_id.is_empty() {
            return Ok(());
        }
        let named = call.and_then(mcp_call);
        if let Some((name, _, _)) = &named {
            self.tool_names.insert(call_id.clone(), name.clone());
        }
        if !completed || named.is_none() || self.tool_index.contains_key(&call_id) {
            return Ok(());
        }
        let (name, _, arguments) = named.expect("checked above");
        self.emit_tool_call(&call_id, &name, &arguments, true, effects);
        Ok(())
    }

    fn on_partial_tool_call(
        &mut self,
        body: &[u8],
        effects: &mut Effects,
    ) -> Result<(), CursorError> {
        let mut call_id = String::new();
        let mut call = None;
        let mut delta = String::new();
        let mut reader = pb::Reader::new(body);
        while let Some((field, value)) = reader.next_field()? {
            match (field, value) {
                (1, pb::Value::Bytes(v)) => {
                    call_id = String::from_utf8_lossy(v).into_owned();
                }
                (2, pb::Value::Bytes(v)) => call = Some(v),
                (3, pb::Value::Bytes(v)) => {
                    delta = String::from_utf8_lossy(v).into_owned();
                }
                _ => {}
            }
        }
        if call_id.is_empty() || delta.is_empty() {
            return Ok(());
        }
        let named = call.and_then(mcp_call);
        if let Some((name, _, _)) = &named {
            self.tool_names.insert(call_id.clone(), name.clone());
        }
        if named.is_none() && !self.tool_index.contains_key(&call_id) {
            return Ok(());
        }
        let name = self.tool_names.get(&call_id).cloned().unwrap_or_default();
        self.emit_tool_call(&call_id, &name, &delta, true, effects);
        Ok(())
    }

    fn tool_index(&mut self, call_id: &str) -> u64 {
        if let Some(index) = self.tool_index.get(call_id) {
            return *index;
        }
        let index = self.next_tool_index;
        self.next_tool_index += 1;
        self.tool_index.insert(call_id.to_owned(), index);
        index
    }

    fn tool_call_chunk(&self, index: u64, id: &str, name: &str, arguments: &str) -> Vec<u8> {
        self.chunk(
            serde_json::json!({
                "tool_calls": [{
                    "index": index,
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments },
                }]
            }),
            None,
        )
    }

    fn stop_reason(&self) -> &'static str {
        if self.tool_activity {
            "tool_calls"
        } else {
            "stop"
        }
    }

    fn emit_tool_call(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &str,
        include_name: bool,
        effects: &mut Effects,
    ) {
        let index = self.tool_index(call_id);
        self.ensure_role(effects);
        self.tool_activity = true;
        let first = self.claimed_tool_calls.insert(call_id.to_owned());
        let name = if first && include_name { name } else { "" };
        effects
            .sse
            .extend(self.tool_call_chunk(index, call_id, name, arguments));
    }

    fn reasoning_chunk(&self, text: &str) -> Vec<u8> {
        self.chunk(serde_json::json!({"reasoning_content": text}), None)
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Vec<u8> {
        let body = serde_json::json!({
            "id": self.response_id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }],
        });
        sse_data(&body)
    }

    fn finish(&mut self, reason: &str) -> Vec<u8> {
        let mut out = self.chunk(serde_json::json!({}), Some(reason));
        if let Some(usage) = self.usage {
            let prompt = usage
                .input_tokens
                .max(usage.cache_read.saturating_add(usage.cache_write));
            let cached = usage.cache_read.min(prompt);
            let body = serde_json::json!({
                "id": self.response_id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": usage.output_tokens,
                    "total_tokens": prompt.saturating_add(usage.output_tokens),
                    "prompt_tokens_details": { "cached_tokens": cached },
                    "completion_tokens_details": { "reasoning_tokens": usage.reasoning },
                },
            });
            out.extend(sse_data(&body));
        }
        out.extend(self.done());
        out
    }

    fn error_chunk(&self, message: &str, kind: &str) -> Vec<u8> {
        let body = serde_json::json!({
            "id": self.response_id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "error",
            }],
            "error": {
                "message": message,
                "type": kind,
            }
        });
        sse_data(&body)
    }

    fn done(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SSE_DONE.len() + 14);
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(SSE_DONE.as_bytes());
        out.extend_from_slice(b"\n\n");
        out
    }
}

fn sse_data(value: &Value) -> Vec<u8> {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    let mut out = Vec::with_capacity(text.len() + 8);
    out.extend_from_slice(b"data: ");
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(b"\n\n");
    out
}

fn client_message(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    pb::put_bytes(&mut out, field, body);
    out
}

fn parse_turn_usage(body: &[u8]) -> Result<Usage, CursorError> {
    let mut usage = Usage::default();
    let mut reader = pb::Reader::new(body);
    while let Some((field, value)) = reader.next_field()? {
        if let pb::Value::Varint(v) = value {
            match field {
                1 => usage.input_tokens = v,
                2 => usage.output_tokens = v,
                3 => usage.cache_read = v,
                4 => usage.cache_write = v,
                5 => usage.reasoning = v,
                _ => {}
            }
        }
    }
    Ok(usage)
}

fn json_error_message(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    if let Some(message) = error.get("message").and_then(Value::as_str) {
        return Some(message.to_owned());
    }
    if let Some(text) = error.as_str() {
        return Some(text.to_owned());
    }
    Some(value.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub message: String,
    pub model_unavailable: bool,
}

impl Refusal {
    pub fn status(&self) -> u16 {
        match self.code.as_str() {
            "invalid_argument" | "failed_precondition" => 400,
            "not_found" => 404,
            "unauthenticated" => 401,
            "permission_denied" => 403,
            "resource_exhausted" => 429,
            "unavailable" => 503,
            _ => 502,
        }
    }
}

pub fn refusal(frame: &Frame) -> Option<Refusal> {
    if frame.payload.first() != Some(&b'{') {
        return None;
    }
    let value: Value = serde_json::from_slice(&frame.payload).ok()?;
    let error = value.get("error")?;
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let message = refusal_message(&value).unwrap_or_else(|| {
        if code.is_empty() {
            "the server refused the turn without saying why".to_owned()
        } else {
            format!("the server refused the turn ({code})")
        }
    });
    let model_unavailable = error
        .get("details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|detail| detail.get("debug"))
        .filter_map(|debug| debug.get("details"))
        .filter_map(|details| details.get("buttons"))
        .filter_map(Value::as_array)
        .flatten()
        .any(|button| button.get("switchModel").is_some());
    Some(Refusal {
        code,
        message,
        model_unavailable,
    })
}

fn refusal_message(value: &Value) -> Option<String> {
    const PLACEHOLDERS: [&str; 2] = ["error", "unknown error"];
    let top = json_error_message(value).filter(|message| {
        let trimmed = message.trim();
        !trimmed.is_empty()
            && !PLACEHOLDERS
                .iter()
                .any(|placeholder| trimmed.eq_ignore_ascii_case(placeholder))
    });
    if top.is_some() {
        return top;
    }
    let details = value.get("error")?.get("details")?.as_array()?;
    for debug in details
        .iter()
        .filter_map(|detail| detail.get("debug"))
        .filter_map(|debug| debug.get("details"))
    {
        for key in ["detail", "title"] {
            if let Some(text) = debug.get(key).and_then(Value::as_str) {
                if !text.trim().is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
    }
    None
}

fn is_composer_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("composer")
}

pub fn to_pivot_response(ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes, TranslateError> {
    let text = std::str::from_utf8(body).map_err(|e| TranslateError::MalformedResponse {
        dialect: "cursor",
        detail: e.to_string(),
    })?;

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: std::collections::BTreeMap<u64, (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut finish_reason = "stop".to_owned();
    let mut usage: Option<Value> = None;
    let mut error: Option<Value> = None;
    let mut id = String::new();
    let mut model = ctx.upstream_model.to_owned();
    let mut created = 0u64;

    for line in text.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .unwrap_or(line.trim())
            .trim();
        if candidate.is_empty() || candidate == SSE_DONE {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        if let Some(err) = value.get("error") {
            error = Some(err.clone());
            continue;
        }
        if let Some(u) = value.get("usage").filter(|u| !u.is_null()) {
            usage = Some(u.clone());
        }
        if let Some(chunk_id) = value.get("id").and_then(Value::as_str) {
            id = chunk_id.to_owned();
        }
        if let Some(chunk_model) = value.get("model").and_then(Value::as_str) {
            model = chunk_model.to_owned();
        }
        if let Some(c) = value.get("created").and_then(Value::as_u64) {
            created = c;
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            continue;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(piece) = delta.get("content").and_then(Value::as_str) {
                content.push_str(piece);
            }
            if let Some(piece) = delta.get("reasoning_content").and_then(Value::as_str) {
                reasoning.push_str(piece);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let idx = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let entry = tool_calls.entry(idx).or_default();
                    if let Some(call_id) = call.get("id").and_then(Value::as_str) {
                        if !call_id.is_empty() {
                            entry.0 = call_id.to_owned();
                        }
                    }
                    if let Some(func) = call.get("function") {
                        if let Some(name) = func.get("name").and_then(Value::as_str) {
                            if !name.is_empty() {
                                entry.1 = name.to_owned();
                            }
                        }
                        if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                            entry.2.push_str(args);
                        }
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            finish_reason = reason.to_owned();
        }
    }

    if let Some(error) = error {
        let body = serde_json::json!({ "error": error });
        return serde_json::to_vec(&body).map(Bytes::from).map_err(|e| {
            TranslateError::MalformedResponse {
                dialect: "cursor",
                detail: e.to_string(),
            }
        });
    }

    if id.is_empty() {
        id = format!("chatcmpl-{}", uuid_from_hash(&content));
    }
    let content_val = if content.is_empty() && !tool_calls.is_empty() {
        Value::Null
    } else {
        Value::String(content)
    };
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": content_val,
    });
    if !reasoning.is_empty() {
        message["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        let calls: Vec<Value> = tool_calls
            .into_values()
            .map(|(call_id, name, args)| {
                serde_json::json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args,
                    }
                })
            })
            .collect();
        message["tool_calls"] = Value::Array(calls);
    }
    let mut response = serde_json::json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
    });
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    serde_json::to_vec(&response)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "cursor",
            detail: e.to_string(),
        })
}

pub fn to_anthropic_response(_ctx: &TranslateCtx<'_>, body: &[u8]) -> Result<Bytes, TranslateError> {
    let pivot = to_pivot_response(_ctx, body)?;
    let value: Value =
        serde_json::from_slice(&pivot).map_err(|e| TranslateError::MalformedResponse {
            dialect: "cursor",
            detail: e.to_string(),
        })?;
    if let Some(error) = value.get("error") {
        return Err(TranslateError::MalformedResponse {
            dialect: "cursor",
            detail: json_error_message(&value).unwrap_or_else(|| error.to_string()),
        });
    }
    let out = crate::openai::pivot_response_to_anthropic(&value)?;
    serde_json::to_vec(&out)
        .map(Bytes::from)
        .map_err(|e| TranslateError::MalformedResponse {
            dialect: "cursor",
            detail: e.to_string(),
        })
}
