use std::path::PathBuf;

use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body as AxumBody;
use axum::extract::Path as RoutePath;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use futures_util::Stream;
use mr_core::dialect::Dialect;
use serde_json::Value;

use crate::local_api::{now_seconds, valid_id, write_atomic_async, Authorized};
use crate::server::AppState;

const MAX_STORED_BYTES: usize = 8 * 1024 * 1024;

const TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "incomplete"];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/responses/{id}", get(retrieve).delete(delete))
        .route("/v1/responses/{id}/cancel", post(cancel))
        .route("/v1/responses/{id}/input_items", get(input_items))
}

pub fn asked_to_store(request_body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(request_body)
        .ok()
        .and_then(|request| request.get("store").and_then(Value::as_bool))
        == Some(true)
}

pub fn record_while_streaming(
    app: AppState,
    request_body: Vec<u8>,
    response: Response,
) -> Response {
    if !response.status().is_success() {
        return response;
    }
    let is_event_stream = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
        .unwrap_or(false);
    if is_event_stream {
        return response;
    }
    let status = response.status().as_u16();
    let (parts, body) = response.into_parts();
    let body = AxumBody::from_stream(RecordingBody {
        inner: body.into_data_stream(),
        app,
        request: request_body,
        status,
        collected: Vec::new(),
        overflowed: false,
        finished: false,
    });
    Response::from_parts(parts, body)
}

struct RecordingBody<S> {
    inner: S,
    app: AppState,
    request: Vec<u8>,
    status: u16,
    collected: Vec<u8>,
    overflowed: bool,
    finished: bool,
}

impl<S> Drop for RecordingBody<S> {
    fn drop(&mut self) {
        if !self.finished && !self.collected.is_empty() {
            tracing::debug!(
                bytes = self.collected.len(),
                "a stored response was abandoned before it ended; it is not recorded"
            );
        }
    }
}

impl<S, E> Stream for RecordingBody<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if !this.overflowed {
                    if this.collected.len() + chunk.len() > MAX_STORED_BYTES {
                        this.overflowed = true;
                        this.collected = Vec::new();
                    } else {
                        this.collected.extend_from_slice(&chunk);
                    }
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.finished = true;
                this.collected = Vec::new();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finished = true;
                if this.overflowed {
                    tracing::warn!(
                        limit = MAX_STORED_BYTES,
                        "a response was too large to record; it is not stored"
                    );
                } else if !this.collected.is_empty() {
                    let body = std::mem::take(&mut this.collected);
                    let request = std::mem::take(&mut this.request);
                    let app = this.app.clone();
                    let status = this.status;
                    tokio::spawn(async move {
                        record(&app, &request, status, &body).await;
                    });
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub async fn record(
    _app: &AppState,
    request_body: &[u8],
    response_status: u16,
    response_body: &[u8],
) {
    if !(200..300).contains(&response_status) {
        return;
    }

    let Ok(request) = serde_json::from_slice::<Value>(request_body) else {
        return;
    };
    if request.get("store").and_then(Value::as_bool) != Some(true) {
        return;
    }

    let Ok(response) = serde_json::from_slice::<Value>(response_body) else {
        return;
    };
    if !response.is_object() {
        return;
    }
    let Some(id) = response.get("id").and_then(Value::as_str) else {
        return;
    };
    if !valid_id(id) {
        tracing::warn!(
            id = %id,
            "refusing to record a response whose id is not a safe file name"
        );
        return;
    }
    if response_body.len() > MAX_STORED_BYTES {
        tracing::warn!(
            id = %id,
            bytes = response_body.len(),
            limit = MAX_STORED_BYTES,
            "the response is too large to record; it is not stored"
        );
        return;
    }

    let envelope = envelope_bytes(response_body, request_body);
    if let Err(error) = write_atomic_async(record_path(id), envelope).await {
        tracing::warn!(id = %id, error = %error, "a response could not be recorded");
    }
}

async fn retrieve(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    with_record(&id, |record| {
        raw_json_response(StatusCode::OK, record.response.get().as_bytes())
    })
    .await
}

async fn delete(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    if !valid_id(&id) {
        return not_stored(&id);
    }
    match remove_record(&id).await {
        Ok(true) => crate::server::json_response(
            StatusCode::OK,
            serde_json::json!({
                "id": id,
                "object": "response.deleted",
                "deleted": true,
            }),
        ),
        Ok(false) => not_stored(&id),
        Err(error) => internal_error(&error),
    }
}

async fn cancel(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    with_record(&id, |record| {
    let status = serde_json::from_str::<Value>(record.response.get())
        .ok()
        .and_then(|value| {
            value
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    if let Some(status) = status.as_deref().filter(|status| TERMINAL.contains(status)) {
        return refusal(
            StatusCode::BAD_REQUEST,
            &format!(
                "response \"{id}\" is already {status} and cannot be cancelled: the relay records a \
                 response only after it has finished, so there is no in-flight upstream request to \
                 cancel"
            ),
        );
    }
    raw_json_response(StatusCode::OK, record.response.get().as_bytes())
    }).await
}

async fn input_items(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    with_record(&id, |record| {
        let items = items_from_request(record.request.as_ref());
        crate::server::json_response(StatusCode::OK, list_envelope(items))
    })
    .await
}

#[derive(serde::Deserialize)]
struct StoredRecord<'a> {
    #[serde(borrow)]
    response: &'a serde_json::value::RawValue,
    #[serde(default)]
    request: Option<Value>,
}

fn parse_record(bytes: &[u8]) -> Result<StoredRecord<'_>, String> {
    serde_json::from_slice(bytes)
        .map_err(|error| format!("the stored record is not readable: {error}"))
}

fn storage_root() -> PathBuf {
    mr_core::config::state_dir().join("responses")
}

fn record_path(id: &str) -> PathBuf {
    storage_root().join(format!("{id}.json"))
}

fn envelope_bytes(response_body: &[u8], request_body: &[u8]) -> Vec<u8> {
    let request = match serde_json::from_slice::<Value>(request_body) {
        Ok(_) => request_body,
        Err(_) => b"null",
    };
    let mut out = Vec::with_capacity(response_body.len() + request.len() + 64);
    out.extend_from_slice(br#"{"response":"#);
    out.extend_from_slice(response_body);
    out.extend_from_slice(br#","request":"#);
    out.extend_from_slice(request);
    out.extend_from_slice(br#","stored_at":"#);
    out.extend_from_slice(now_seconds().to_string().as_bytes());
    out.push(b'}');
    out
}

fn items_from_request(request: Option<&Value>) -> Vec<Value> {
    let Some(input) = request.and_then(|request| request.get("input")) else {
        return Vec::new();
    };
    match input {
        Value::Array(values) => values.iter().map(item_from_input).collect(),
        Value::String(text) => vec![user_message_item(text)],
        _ => Vec::new(),
    }
}

fn item_from_input(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let kind = fields
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message");
            let mut item = serde_json::Map::new();
            item.insert("type".to_owned(), Value::String(kind.to_owned()));
            item.insert("id".to_owned(), Value::String(item_id(kind)));
            for (key, value) in fields {
                if key == "type" || key == "id" {
                    continue;
                }
                item.insert(key.clone(), value.clone());
            }
            Value::Object(item)
        }
        other => serde_json::json!({
            "type": "message",
            "id": item_id("message"),
            "content": other,
        }),
    }
}

fn user_message_item(text: &str) -> Value {
    serde_json::json!({
        "type": "message",
        "id": item_id("message"),
        "role": "user",
        "content": text,
    })
}

fn item_id(kind: &str) -> String {
    let prefix = if kind == "message" { "msg" } else { "item" };
    format!("{prefix}_{}", mr_core::ids::new_id())
}

fn list_envelope(items: Vec<Value>) -> Value {
    let first_id = items
        .first()
        .and_then(|item| item.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    let last_id = items
        .last()
        .and_then(|item| item.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    serde_json::json!({
        "object": "list",
        "data": items,
        "first_id": first_id,
        "last_id": last_id,
        "has_more": false,
    })
}

fn refusal(status: StatusCode, message: &str) -> Response {
    crate::server::error_response(status, Dialect::OpenAi, "invalid_request_error", message)
}

fn not_stored(id: &str) -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        &format!(
            "no response with id \"{id}\" is stored here. The relay records a response only when the \
             request that produced it set \"store\": true, and it never keeps one that was not asked \
             for."
        ),
    )
}

fn internal_error(error: &str) -> Response {
    crate::server::error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        Dialect::OpenAi,
        "internal_error",
        &format!("the stored response could not be read: {error}"),
    )
}

fn raw_json_response(status: StatusCode, bytes: &[u8]) -> Response {
    let mut response = Response::new(AxumBody::from(bytes.to_vec()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

async fn with_record(id: &str, respond: impl FnOnce(StoredRecord<'_>) -> Response) -> Response {
    if !valid_id(id) {
        return not_stored(id);
    }
    let bytes = match read_record(id).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return not_stored(id),
        Err(error) => return internal_error(&error),
    };
    match parse_record(&bytes) {
        Ok(record) => respond(record),
        Err(error) => internal_error(&error),
    }
}

async fn read_record(id: &str) -> Result<Option<Vec<u8>>, String> {
    let path = record_path(id);
    match tokio::task::spawn_blocking(move || std::fs::read(&path)).await {
        Ok(Ok(bytes)) => Ok(Some(bytes)),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("the read task failed: {error}")),
    }
}

async fn remove_record(id: &str) -> Result<bool, String> {
    let path = record_path(id);
    match tokio::task::spawn_blocking(move || std::fs::remove_file(&path)).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("the delete task failed: {error}")),
    }
}
