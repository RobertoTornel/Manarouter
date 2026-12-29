use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body as AxumBody;
use axum::http::StatusCode;
use axum::response::Response;
use mr_core::dialect::Dialect;
use serde::Serialize;
use serde_json::Value;

pub struct Authorized(pub(crate) crate::state::AuthOutcome);

impl axum::extract::FromRequestParts<crate::server::AppState> for Authorized {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &crate::server::AppState,
    ) -> Result<Self, Self::Rejection> {
        crate::server::authorize_request(app, &parts.headers).map(Self)
    }
}

#[derive(Debug)]
pub(crate) struct Refusal {
    status: StatusCode,
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl Refusal {
    pub(crate) fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn not_found(what: &str, id: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "invalid_request_error",
            message: format!("no {what} with id \"{id}\""),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
        }
    }

    pub(crate) fn with_status(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn into_response(self) -> Response {
        crate::server::error_response(self.status, Dialect::OpenAi, self.code, &self.message)
    }
}

pub(crate) fn json_result(result: Result<Value, Refusal>) -> Response {
    match result {
        Ok(value) => crate::server::json_response(StatusCode::OK, value),
        Err(refusal) => refusal.into_response(),
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

pub(crate) fn json_bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec())
}

pub(crate) async fn read_async(path: PathBuf) -> Result<Vec<u8>, String> {
    match tokio::task::spawn_blocking(move || std::fs::read(&path)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("the read task failed: {error}")),
    }
}

const MAX_ID_BYTES: usize = 128;

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = parent.join(format!(".{}.tmp", mr_core::ids::new_id()));
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error.to_string())
        }
    }
}

pub(crate) async fn write_atomic_async(path: PathBuf, bytes: Vec<u8>) -> Result<(), String> {
    match tokio::task::spawn_blocking(move || write_atomic(&path, &bytes)).await {
        Ok(result) => result,
        Err(error) => Err(format!("the write task failed: {error}")),
    }
}

pub(crate) async fn read_bytes(body: AxumBody, max: usize) -> Result<axum::body::Bytes, Refusal> {
    crate::server::read_body(body, max)
        .await
        .map_err(|error| match error {
            crate::server::BodyError::TooLarge => Refusal::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                format!("the request body exceeds {max} bytes"),
            ),
            crate::server::BodyError::Read(detail) => Refusal::bad_request(
                "invalid_request_error",
                format!("the request body could not be read: {detail}"),
            ),
        })
}

pub(crate) async fn read_json_body(body: AxumBody, max: usize) -> Result<Value, Refusal> {
    let bytes = read_bytes(body, max).await?;
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("the request body is not valid JSON: {error}"),
        )
    })
}

pub(crate) fn page<T>(items: &[T], start: usize, limit: usize) -> Page<'_, T> {
    let page: Vec<&T> = items.iter().skip(start).take(limit).collect();
    let has_more = items.len() > start + page.len();
    Page {
        items: page,
        has_more,
    }
}

pub(crate) struct Page<'a, T> {
    pub items: Vec<&'a T>,
    pub has_more: bool,
}
