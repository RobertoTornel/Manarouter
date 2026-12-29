use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorBody {
    #[default]
    Auto,
    Openai,
    Anthropic,
    CommandCode,
    Empty,
}

impl ErrorBody {
    pub fn resolve(self) -> ErrorBody {
        match self {
            ErrorBody::Auto => ErrorBody::Openai,
            other => other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Fault {
    pub delay_ms: u64,
    pub ttfb_ms: u64,
    pub slow_first_token_ms: u64,
    pub chunk_delay_ms: u64,
    pub status: u16,
    pub retry_after_secs: u64,
    pub error_body: ErrorBody,
    pub fail_after_chunks: usize,
    pub fail_after_bytes: usize,
    pub malformed_json: bool,
    pub content: Option<String>,
    pub include_tool_call: bool,
    pub include_usage: bool,
}

impl Fault {
    pub fn merge(&self, patch: &FaultPatch) -> Fault {
        Fault {
            delay_ms: patch.delay_ms.unwrap_or(self.delay_ms),
            ttfb_ms: patch.ttfb_ms.unwrap_or(self.ttfb_ms),
            slow_first_token_ms: patch
                .slow_first_token_ms
                .unwrap_or(self.slow_first_token_ms),
            chunk_delay_ms: patch.chunk_delay_ms.unwrap_or(self.chunk_delay_ms),
            status: patch.status.unwrap_or(self.status),
            retry_after_secs: patch.retry_after_secs.unwrap_or(self.retry_after_secs),
            error_body: patch.error_body.unwrap_or(self.error_body),
            fail_after_chunks: patch.fail_after_chunks.unwrap_or(self.fail_after_chunks),
            fail_after_bytes: patch.fail_after_bytes.unwrap_or(self.fail_after_bytes),
            malformed_json: patch.malformed_json.unwrap_or(self.malformed_json),
            content: patch.content.clone().or_else(|| self.content.clone()),
            include_tool_call: patch.include_tool_call.unwrap_or(self.include_tool_call),
            include_usage: patch.include_usage.unwrap_or(self.include_usage),
        }
    }

    pub fn forces_error(&self) -> bool {
        self.status >= 400 || self.error_body != ErrorBody::Auto
    }

    pub fn effective_status(&self) -> u16 {
        if self.status != 0 {
            self.status
        } else if self.forces_error() {
            500
        } else {
            200
        }
    }

    pub fn content_or_default(&self) -> &str {
        self.content.as_deref().unwrap_or(crate::DEFAULT_CONTENT)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FaultPatch {
    pub delay_ms: Option<u64>,
    pub ttfb_ms: Option<u64>,
    pub slow_first_token_ms: Option<u64>,
    pub chunk_delay_ms: Option<u64>,
    pub status: Option<u16>,
    pub retry_after_secs: Option<u64>,
    pub error_body: Option<ErrorBody>,
    pub fail_after_chunks: Option<usize>,
    pub fail_after_bytes: Option<usize>,
    pub malformed_json: Option<bool>,
    pub content: Option<String>,
    pub include_tool_call: Option<bool>,
    pub include_usage: Option<bool>,
}

const RESET_EPOCH_SECS: u64 = 1_767_225_600;

pub fn reset_at(retry_after_secs: u64) -> String {
    let secs = RESET_EPOCH_SECS.saturating_add(retry_after_secs);
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn error_envelope(
    style: ErrorBody,
    status: u16,
    message: &str,
    retry_after_secs: u64,
) -> String {
    let retry_hint = retry_after_secs > 0;
    let reset = reset_at(retry_after_secs);
    match style.resolve() {
        ErrorBody::Anthropic => {
            let kind = match status {
                429 => "rate_limit_error",
                s if (400..500).contains(&s) => "invalid_request_error",
                _ => "api_error",
            };
            let mut err = serde_json::Map::new();
            err.insert("type".into(), kind.into());
            err.insert("message".into(), message.into());
            if retry_hint {
                err.insert("retry_after".into(), retry_after_secs.into());
                err.insert("reset_at".into(), reset.as_str().into());
            }
            serde_json::json!({"type": "error", "error": serde_json::Value::Object(err)})
                .to_string()
        }
        ErrorBody::CommandCode => {
            let mut err = serde_json::Map::new();
            err.insert("message".into(), message.into());
            if retry_hint {
                err.insert("retry_after".into(), retry_after_secs.into());
                err.insert("reset_at".into(), reset.as_str().into());
            }
            serde_json::json!({"success": false, "error": serde_json::Value::Object(err)})
                .to_string()
        }
        ErrorBody::Empty => String::new(),
        ErrorBody::Openai | ErrorBody::Auto => {
            let kind = match status {
                429 => "rate_limit_error",
                s if (400..500).contains(&s) => "invalid_request_error",
                _ => "server_error",
            };
            let code = if status == 429 {
                "rate_limit_exceeded"
            } else {
                "mock_error"
            };
            let mut err = serde_json::Map::new();
            err.insert("message".into(), message.into());
            err.insert("type".into(), kind.into());
            err.insert("param".into(), serde_json::Value::Null);
            err.insert("code".into(), code.into());
            if retry_hint {
                err.insert("retry_after".into(), retry_after_secs.into());
                err.insert("reset_at".into(), reset.as_str().into());
            }
            serde_json::json!({"error": serde_json::Value::Object(err)}).to_string()
        }
    }
}

#[cfg(test)]
mod contract {
    use super::{Fault, FaultPatch};

    #[test]
    fn request_fault_patches_leave_the_shared_baseline_intact() {
        let baseline = Fault {
            status: 503,
            delay_ms: 20,
            include_usage: true,
            ..Default::default()
        };
        let request: FaultPatch =
            serde_json::from_str(r#"{"status":429,"retry_after_secs":2,"include_usage":false}"#)
                .unwrap();
        let reply = baseline.merge(&request);
        assert_eq!(reply.effective_status(), 429);
        assert_eq!(reply.retry_after_secs, 2);
        assert_eq!(reply.delay_ms, 20);
        assert!(!reply.include_usage);
        assert_eq!(baseline.effective_status(), 503);
        assert!(baseline.include_usage);
    }
}
