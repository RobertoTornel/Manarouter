use std::time::Instant;

use mr_core::usage::TokenUsage;
use mr_dialects::sse::Framer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub trait UsageSink {
    fn publish(&self, bytes: u64, usage: GenerationUsage);
}

impl<T: UsageSink> UsageSink for Option<T> {
    fn publish(&self, bytes: u64, usage: GenerationUsage) {
        if let Some(sink) = self {
            sink.publish(bytes, usage);
        }
    }
}

impl<A: UsageSink, B: UsageSink> UsageSink for (A, B) {
    fn publish(&self, bytes: u64, usage: GenerationUsage) {
        self.0.publish(bytes, usage);
        self.1.publish(bytes, usage);
    }
}

pub struct ObservedBody<B, S: UsageSink> {
    inner: B,
    sink: S,
    tap: Option<UsageTap>,
    bytes: u64,
}

impl<B, S: UsageSink> ObservedBody<B, S> {
    pub fn new(inner: B, sink: S) -> Self {
        Self {
            inner,
            sink,
            tap: Some(UsageTap::new()),
            bytes: 0,
        }
    }

    fn finish(&mut self) {
        if let Some(tap) = self.tap.take() {
            self.sink.publish(self.bytes, tap.finish());
        }
    }
}

impl<B, S: UsageSink> Drop for ObservedBody<B, S> {
    fn drop(&mut self) {
        self.finish();
    }
}

impl<B, S> http_body::Body for ObservedBody<B, S>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
    S: UsageSink + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_frame(cx);
        match &poll {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                if let (Some(tap), Some(data)) = (&mut this.tap, frame.data_ref()) {
                    this.bytes += data.len() as u64;
                    tap.observe_chunk(data);
                }
            }
            std::task::Poll::Ready(None) => this.finish(),
            _ => {}
        }
        poll
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationUsage {
    pub usage: TokenUsage,
    pub cost_cents: Option<u64>,
    pub generation_ms: Option<u64>,
}

impl GenerationUsage {
    pub fn is_empty(&self) -> bool {
        self.usage.is_empty() && self.cost_cents.is_none() && self.generation_ms.is_none()
    }
}

#[derive(Debug, Default)]
pub struct UsageTap {
    usage: TokenUsage,
    cost_cents: Option<u64>,
    first_output_at: Option<Instant>,
    last_output_at: Option<Instant>,
    framer: Framer,
    gave_up: bool,
}

const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

impl UsageTap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe_chunk(&mut self, bytes: &[u8]) {
        if self.gave_up {
            return;
        }
        self.framer.push(bytes);
        while let Some((frame, raw)) = self.framer.next_raw() {
            let at = Instant::now();
            if frame.data.is_empty() {
                self.ingest_text(&String::from_utf8_lossy(&raw), at);
            } else {
                self.ingest_text(&frame.data, at);
            }
        }
        if self.framer.pending().len() > MAX_PENDING_BYTES {
            let _ = self.framer.take_tail();
            self.gave_up = true;
        }
    }

    pub fn finish(mut self) -> GenerationUsage {
        if !self.framer.pending().is_empty() {
            let pending = String::from_utf8_lossy(self.framer.pending()).into_owned();
            let at = Instant::now();
            self.ingest_text(&pending, at);
            let _ = self.framer.take_tail();
        }
        GenerationUsage {
            usage: self.usage,
            cost_cents: self.cost_cents,
            generation_ms: match (self.first_output_at, self.last_output_at) {
                (Some(first), Some(last)) => {
                    let millis =
                        last.duration_since(first).as_millis().min(u64::MAX as u128) as u64;
                    (millis > 0).then_some(millis)
                }
                _ => None,
            },
        }
    }

    fn mark_output(&mut self, at: Instant) {
        if self.first_output_at.is_none() {
            self.first_output_at = Some(at);
        }
        self.last_output_at = Some(at);
    }

    fn ingest_text(&mut self, text: &str, at: Instant) {
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            self.ingest_value(&value, at);
            return;
        }

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            let payload = line
                .strip_prefix("data:")
                .or_else(|| line.strip_prefix("event:"))
                .or_else(|| line.strip_prefix("id:"))
                .or_else(|| line.strip_prefix("retry:"))
                .unwrap_or(line)
                .trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                self.ingest_value(&value, at);
            }
        }
    }

    fn ingest_value(&mut self, value: &Value, at: Instant) {
        let reported = usage_from_frame(value);
        if !reported.is_empty() {
            self.usage = self.usage.merged_with(reported);
        }
        if let Some(cost) = cost_from_frame(value) {
            self.cost_cents = Some(cost);
        }
        if carries_output(value) {
            self.mark_output(at);
        }
    }
}

fn usage_from_frame(value: &Value) -> TokenUsage {
    match value {
        Value::Array(items) => items.iter().fold(TokenUsage::default(), |acc, item| {
            acc.merged_with(usage_from_frame(item))
        }),
        _ => {
            let direct = TokenUsage::from_response_value(value);
            if !direct.is_empty() {
                return direct;
            }
            for key in ["response", "message", "data"] {
                if let Some(inner) = value.get(key) {
                    let nested = TokenUsage::from_response_value(inner);
                    if !nested.is_empty() {
                        return nested;
                    }
                }
            }
            TokenUsage::default()
        }
    }
}

fn cost_from_frame(value: &Value) -> Option<u64> {
    let inner = value.get("response").unwrap_or(value);
    if let Some(cost) = cost_from_value(inner) {
        return Some(cost);
    }
    for key in [
        "message",
        "data",
        "usage",
        "usageMetadata",
        "usage_metadata",
        "totalUsage",
    ] {
        if let Some(nested) = inner.get(key) {
            if let Some(cost) = cost_from_value(nested) {
                return Some(cost);
            }
        }
    }
    for key in ["providerMetadata", "provider_metadata", "metadata"] {
        if let Some(metadata) = inner.get(key) {
            if let Some(gateway) = metadata.get("gateway") {
                if let Some(cost) = cost_from_value(gateway) {
                    return Some(cost);
                }
            }
            if let Some(cost) = cost_from_value(metadata) {
                return Some(cost);
            }
        }
    }
    None
}

fn cost_from_value(value: &Value) -> Option<u64> {
    if value.is_number() || value.is_string() {
        if let Some(cents) = as_dollar_amount(value) {
            return Some(cents);
        }
    } else if let Some(usage) = value.get("usage") {
        if usage.is_number() || usage.is_string() {
            if let Some(cents) = as_dollar_amount(usage) {
                return Some(cents);
            }
        }
    }
    const COST_KEYS: &[&str] = &[
        "cost",
        "total_cost",
        "totalCost",
        "gateway_cost",
        "gatewayCost",
        "cost_usd",
        "costUsd",
        "usd_cost",
        "amount",
        "total_amount",
    ];
    for key in COST_KEYS {
        if let Some(found) = value.get(*key) {
            if let Some(cents) = as_dollar_amount(found) {
                return Some(cents);
            }
        }
    }
    None
}

fn as_dollar_amount(value: &Value) -> Option<u64> {
    let dollars = value.as_f64().or_else(|| {
        value
            .as_str()
            .map(|text| text.trim().trim_start_matches('$').replace(',', ""))
            .and_then(|text| text.parse::<f64>().ok())
    })?;
    if !dollars.is_finite() || dollars < 0.0 {
        return None;
    }
    let cents = (dollars * 100.0).round();
    if cents >= u64::MAX as f64 {
        return None;
    }
    Some(cents as u64)
}

fn carries_output(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(carries_output),
        Value::Object(map) => {
            if object_carries_output(value) {
                return true;
            }
            for key in ["response", "message", "data"] {
                if let Some(inner) = map.get(key) {
                    if (inner.is_object() || inner.is_array()) && carries_output(inner) {
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn object_carries_output(value: &Value) -> bool {
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if delta_carries_output(delta) {
                    return true;
                }
            }
            if let Some(message) = choice.get("message") {
                if delta_carries_output(message) {
                    return true;
                }
            }
        }
    }

    if anthropic_delta_carries_output(value) {
        return true;
    }

    if typed_delta_carries_output(value) {
        return true;
    }

    if value
        .get("item")
        .and_then(|i| i.get("type"))
        .and_then(Value::as_str)
        == Some("function_call")
    {
        return true;
    }

    if google_carries_output(value) {
        return true;
    }

    false
}

fn delta_carries_output(delta: &Value) -> bool {
    if non_empty_str(delta, "content")
        || non_empty_str(delta, "reasoning_content")
        || non_empty_str(delta, "reasoning")
    {
        return true;
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(function) = call.get("function") {
                if non_empty_str(function, "arguments") || non_empty_str(function, "name") {
                    return true;
                }
            }
            if non_empty_str(call, "arguments") {
                return true;
            }
        }
    }
    if let Some(function) = delta.get("function_call") {
        if non_empty_str(function, "arguments") || non_empty_str(function, "name") {
            return true;
        }
    }
    false
}

fn anthropic_delta_carries_output(value: &Value) -> bool {
    let Some(delta) = value.get("delta") else {
        return false;
    };
    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
        "text_delta" => non_empty_str(delta, "text"),
        "thinking_delta" => non_empty_str(delta, "thinking"),
        "input_json_delta" => non_empty_str(delta, "partial_json"),
        _ => false,
    }
}

fn typed_delta_carries_output(value: &Value) -> bool {
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        return false;
    };
    if kind == "tool-call" {
        return value.get("input").is_some() || non_empty_str(value, "toolName");
    }
    if !kind.contains("delta") {
        return false;
    }
    non_empty_str(value, "delta") || non_empty_str(value, "text")
}

fn google_carries_output(value: &Value) -> bool {
    let Some(candidates) = value.get("candidates").and_then(Value::as_array) else {
        return false;
    };
    for candidate in candidates {
        let parts = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array);
        let Some(parts) = parts else {
            continue;
        };
        for part in parts {
            if non_empty_str(part, "text") {
                return true;
            }
            if part.get("functionCall").is_some() {
                return true;
            }
        }
    }
    false
}

fn non_empty_str(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}
