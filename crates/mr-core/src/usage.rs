use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CHARS_PER_TOKEN: u64 = 4;

pub fn estimate_tokens_from_bytes(bytes: u64) -> u64 {
    bytes / CHARS_PER_TOKEN
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

impl TokenUsage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
    }

    pub fn total(&self) -> u64 {
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.output_tokens.unwrap_or(0))
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let cached = self.cache_read_tokens?;
        match self.input_tokens {
            Some(input) if input > 0 => Some((cached as f64 / input as f64).clamp(0.0, 1.0)),
            _ => None,
        }
    }
}

fn count_at(value: &Value, paths: &[&[&str]]) -> Option<u64> {
    for path in paths {
        let mut cursor = value;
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
        if !found {
            continue;
        }
        if let Some(n) = as_token_count(cursor) {
            return Some(n);
        }
    }
    None
}

fn as_token_count(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(f) = value.as_f64() {
        if f.is_finite() && f >= 0.0 {
            let rounded = f.round();
            if rounded < u64::MAX as f64 {
                return Some(rounded as u64);
            }
        }
        return None;
    }
    value.as_str().and_then(|s| s.trim().parse::<u64>().ok())
}

impl TokenUsage {
    pub fn from_usage_object(usage: &Value) -> Self {
        let raw_input = count_at(
            usage,
            &[
                &["prompt_tokens"],
                &["input_tokens"],
                &["promptTokenCount"],
                &["inputTokens"],
            ],
        );
        let output_tokens = count_at(
            usage,
            &[
                &["completion_tokens"],
                &["output_tokens"],
                &["candidatesTokenCount"],
                &["outputTokens"],
            ],
        );
        let cache_read_tokens = count_at(
            usage,
            &[
                &["prompt_tokens_details", "cached_tokens"],
                &["prompt_tokens_details", "cache_read_tokens"],
                &["prompt_tokens_details", "cached_prompt_tokens"],
                &["input_tokens_details", "cached_tokens"],
                &["input_tokens_details", "cache_read_tokens"],
                &["cache_read_input_tokens"],
                &["prompt_cache_hit_tokens"],
                &["prompt_cache_read_tokens"],
                &["cachedContentTokenCount"],
                &["cacheReadInputTokens"],
                &["cache_read_tokens"],
                &["cached_tokens"],
                &["inputTokenDetails", "cacheReadTokens"],
            ],
        );
        let cache_write_tokens = count_at(
            usage,
            &[
                &["cache_creation_input_tokens"],
                &["cacheCreationInputTokens"],
                &["prompt_tokens_details", "cache_write_tokens"],
                &["prompt_tokens_details", "cache_creation_tokens"],
                &["input_tokens_details", "cache_write_tokens"],
                &["input_tokens_details", "cache_creation_tokens"],
                &["cache_write_tokens"],
                &["cache_creation_tokens"],
                &["inputTokenDetails", "cacheWriteTokens"],
            ],
        );
        let anthropic_split = usage.get("prompt_tokens").is_none()
            && usage.get("input_tokens_details").is_none()
            && (usage.get("cache_read_input_tokens").is_some()
                || usage.get("cache_creation_input_tokens").is_some()
                || usage.get("cacheReadInputTokens").is_some()
                || usage.get("cacheCreationInputTokens").is_some());
        let input_tokens = if anthropic_split {
            match (raw_input, cache_read_tokens, cache_write_tokens) {
                (Some(uncached), r, w) => Some(
                    uncached
                        .saturating_add(r.unwrap_or(0))
                        .saturating_add(w.unwrap_or(0)),
                ),
                (None, Some(r), w) => Some(r.saturating_add(w.unwrap_or(0))),
                (None, None, Some(w)) => Some(w),
                (None, None, None) => None,
            }
        } else {
            raw_input
        };
        Self {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        }
    }

    pub fn from_body(body: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Self::default();
        };
        Self::from_response_value(&value)
    }

    pub fn from_response_value(value: &Value) -> Self {
        let inner = value.get("response").unwrap_or(value);

        for key in ["usage", "usageMetadata", "usage_metadata", "totalUsage"] {
            if let Some(usage) = inner.get(key) {
                if !usage.is_null() {
                    let parsed = Self::from_usage_object(usage);
                    if !parsed.is_empty() {
                        return parsed;
                    }
                }
            }
        }

        if inner.get("input_tokens").is_some() || inner.get("output_tokens").is_some() {
            let parsed = Self::from_usage_object(inner);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        Self::default()
    }

    pub fn merged_with(self, later: Self) -> Self {
        fn merge_count(earlier: Option<u64>, later: Option<u64>) -> Option<u64> {
            match (earlier, later) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
        Self {
            input_tokens: merge_count(self.input_tokens, later.input_tokens),
            output_tokens: merge_count(self.output_tokens, later.output_tokens),
            cache_read_tokens: merge_count(self.cache_read_tokens, later.cache_read_tokens),
            cache_write_tokens: merge_count(self.cache_write_tokens, later.cache_write_tokens),
        }
    }
}

pub fn tokens_per_second(output_tokens: Option<u64>, generation_ms: Option<u64>) -> Option<f64> {
    let tokens = output_tokens?;
    let millis = generation_ms?;
    if tokens == 0 || millis == 0 {
        return None;
    }
    Some(tokens as f64 / (millis as f64 / 1000.0))
}
