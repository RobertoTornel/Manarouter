//! The Responses surface: what the relay keeps when a client asks it to remember, and how it is read
//! back.
//!
//! # What is stored, and what is not
//!
//! OpenAI's Responses API lets a client set `"store": true` on a request and later fetch the
//! response object by id. `POST /v1/responses` is proxied by [`crate::server`]; this module is the
//! local half of that contract. [`record`] writes the upstream object to disk **only** when the
//! request asked for it. A response whose request did not ask is not retrievable, and `GET` answers
//! 404 saying so. That is deliberate: a relay that silently retained every prompt would be a
//! transcript archive nobody asked for, and a 404 that explains itself is more honest than a store
//! the client never opted into.
//!
//! One file holds the upstream object, the client request and the time:
//!
//! ```json
//! {"response": <upstream object>, "request": <client object or null>, "stored_at": 1760000000}
//! ```
//!
//! The response is embedded by copying its bytes, not by re-serialising a parsed value, so a client
//! reading it back sees the provider's own numbers and key order rather than this module's opinion
//! of them.
//!
//! # Storage and the id boundary
//!
//! One file per response at `<state_dir>/responses/<id>.json`, written atomically. The id comes from
//! the upstream object and it is the only part of a record that becomes a path, so it is validated
//! before it is ever joined to one: ASCII alphanumerics plus `-`, `_` and `.`, 1 to 128 bytes. That
//! check is a **security boundary**, not a formatting preference — without it an upstream id of
//! `../../config` would let a response body choose which file this process writes and deletes.
//!
//! # What this module refuses to invent
//!
//! `previous_response_id` is not resolved: a stored response is a record, not a conversation
//! replayer, and chaining two stored objects would pretend the relay kept a thread it did not.
//! `cancel` cannot cancel anything either — by the time a response is recorded the relay no longer
//! holds the upstream request — so a finished response is refused with a 400 and an unfinished one
//! is returned untouched rather than reported as cancelled.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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

use crate::local_api::{valid_id, write_atomic_async, Authorized};
use crate::server::AppState;

/// The largest upstream response this module will record, in bytes.
///
/// An 8 MiB response is already far larger than a stored chat answer; the cap exists so a runaway
/// provider cannot fill the operator's disk one proxied request at a time.
const MAX_STORED_BYTES: usize = 8 * 1024 * 1024;

/// The statuses after which there is nothing left to cancel.
const TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "incomplete"];

/// Mount this module's routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/responses/{id}", get(retrieve).delete(delete))
        .route("/v1/responses/{id}/cancel", post(cancel))
        .route("/v1/responses/{id}/input_items", get(input_items))
}

/// Whether a `/v1/responses` request asked for its answer to be kept.
///
/// The dispatch path has to answer this *before* it builds the client response, because an answer is
/// only recordable while it passes through the relay: once the body has been handed to the client it
/// is the client's. Parsing the same body once here and once in [`record`] costs one small JSON parse
/// on a route that has just spent a generation, which is cheaper than keeping a second shape of the
/// same check.
pub fn asked_to_store(request_body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(request_body)
        .ok()
        .and_then(|request| request.get("store").and_then(Value::as_bool))
        == Some(true)
}

/// Make a client response record itself as it is delivered.
///
/// Returns the response unchanged when there is nothing a record could hold: a failed status, or a
/// body that is not a single JSON object. A `text/event-stream` answer is the second case and it is
/// skipped deliberately — an event stream is a sequence of deltas, not the response object a stored
/// response is defined to be, and assembling one here would invent an object the provider never sent.
///
/// The bytes are copied, not re-serialised, so a client reading the record back sees the provider's
/// own numbers and key order. Recording never delays the client: the copy is written when the stream
/// ends, in a task of its own, and a stream the client abandoned mid-way is not recorded at all —
/// the relay has half an answer, and half an answer stored under a completed id would be a lie.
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

/// A body that copies what it forwards, and records it once it has all arrived.
///
/// The copy is bounded by [`MAX_STORED_BYTES`]. On overflow the copy is dropped and the body keeps
/// streaming to the client untouched: a response too large to store is still a response, and the
/// client is never the one who pays for the relay's storage limit.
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
                    // The client's last byte is on its way out; the write happens after it.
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

/// Record a response the relay just proxied, when the request asked for it to be stored.
///
/// A no-op unless the request body is a JSON object with `"store": true`, the upstream answered with
/// a 2xx whose body is a JSON object carrying a safe `id`, and the body fits [`MAX_STORED_BYTES`].
/// Each of those is a reason *not* to write, never a reason to fail the request: the client already
/// has its answer, so a record the relay declined to keep is reported as a warning and nothing else.
pub async fn record(
    _app: &AppState,
    request_body: &[u8],
    response_status: u16,
    response_body: &[u8],
) {
    // The status is not part of the record — the object carries its own `status` field, and copying
    // the HTTP status into it would invent a second source of truth. An error answer is not a
    // response object at all, so it is never recorded.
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
        // The id is client-visible data from the upstream, and it would become a file name. Refuse
        // it loudly: a record that cannot be written safely is not written at all.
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
        // The proxied answer has already been sent. A failed write is a lost record, not a failed
        // request, and the warning is the whole remedy.
        tracing::warn!(id = %id, error = %error, "a response could not be recorded");
    }
}

/// `GET /v1/responses/{id}`.
///
/// Returns the stored upstream object byte-for-byte. Anything that was not stored — including an id
/// this module would never have written — is a 404 that says why, never an empty object.
async fn retrieve(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    with_record(&id, |record| {
        raw_json_response(StatusCode::OK, record.response.get().as_bytes())
    })
    .await
}

/// `DELETE /v1/responses/{id}`.
///
/// Removing the file is the deletion; a second delete has nothing to remove and answers 404, which
/// is what a client that retries a delete should see.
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

/// `POST /v1/responses/{id}/cancel`.
///
/// A recorded response is already finished: the relay records it after the upstream answered, so
/// there is no in-flight request left to cancel. A terminal status is therefore a 400 that explains
/// itself. A record that is somehow not terminal is returned untouched — the relay has no handle to
/// cancel anything with, and claiming a cancellation it did not perform would be worse than saying
/// nothing.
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

/// `GET /v1/responses/{id}/input_items`.
///
/// The items are the request's `input`, given ids this module mints. A string input is the single
/// user message the API's own rule says it is, not an empty list; a request that could not be read
/// back (an old or hand-repaired record) has no items, and says so with an empty list.
async fn input_items(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    with_record(&id, |record| {
        let items = items_from_request(record.request.as_ref());
        crate::server::json_response(StatusCode::OK, list_envelope(items))
    })
    .await
}

// --- The record on disk ---------------------------------------------------------------------

/// A record as it sits on disk, borrowed from the file's bytes.
///
/// `response` is a [`serde_json::value::RawValue`] so the upstream object is returned exactly as it
/// was stored; `stored_at` is deliberately not read, since it is provenance for an operator reading
/// the file, not part of the API's answer.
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

/// The directory every record lives in.
fn storage_root() -> PathBuf {
    mr_core::config::state_dir().join("responses")
}

/// The one path a response id may name.
///
/// The caller must have passed `id` through [`valid_id`]; this function does not re-check, so it is
/// private and only called after the check.
fn record_path(id: &str) -> PathBuf {
    storage_root().join(format!("{id}.json"))
}

/// Build the envelope without re-serialising the upstream object.
///
/// Copying the response's bytes is the point: the stored object is the provider's JSON, not a value
/// this module parsed and printed again. A request body that is not JSON is stored as `null` rather
/// than as a broken fragment, so the envelope itself always parses.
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

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

// --- The list answer ------------------------------------------------------------------------

/// The items `input_items` reports for a stored request.
fn items_from_request(request: Option<&Value>) -> Vec<Value> {
    let Some(input) = request.and_then(|request| request.get("input")) else {
        return Vec::new();
    };
    match input {
        Value::Array(values) => values.iter().map(item_from_input).collect(),
        // The API's own rule: a bare string is one user message. Dropping it would make the item
        // list disagree with the request that produced the response.
        Value::String(text) => vec![user_message_item(text)],
        // A shape this module cannot describe honestly gets an empty list, not an invented item.
        _ => Vec::new(),
    }
}

/// One array element as an item object with an id this module mints.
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
                // A client-supplied item id is a claim this module cannot honour: the id it reports
                // is the one it handed out.
                if key == "type" || key == "id" {
                    continue;
                }
                item.insert(key.clone(), value.clone());
            }
            Value::Object(item)
        }
        // An array element that is not an object is not a documented input shape. Wrapping it keeps
        // what the client sent visible instead of dropping it; no role is invented for it.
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

/// An id in the shape the API uses for items: `msg_` for a message, `item_` otherwise.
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

// --- Answers ---------------------------------------------------------------------------------

fn refusal(status: StatusCode, message: &str) -> Response {
    crate::server::error_response(status, Dialect::OpenAi, "invalid_request_error", message)
}

/// The one answer for every id this module cannot serve.
///
/// An id that was never stored, one that could never have been stored, and one that is not a legal
/// file name all get the same message: distinguishing them would let a caller probe this relay's
/// disk, and none of the three has a response to return.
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

/// A JSON answer whose bytes are already JSON.
///
/// Used by `retrieve` and `cancel` so the stored object is returned as the provider wrote it.
fn raw_json_response(status: StatusCode, bytes: &[u8]) -> Response {
    let mut response = Response::new(AxumBody::from(bytes.to_vec()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

// --- File I/O --------------------------------------------------------------------------------
//
// The atomic-write helpers are the shared ones in `local_api`; only this module's own
// read-and-delete wrappers are defined here, because their `Ok(None)`/`Ok(false)` distinctions are
// the 404 contract of *this* surface.

/// Read a record, off the async runtime's worker threads.
///
/// `Ok(None)` is "no such record", which is a 404; every other failure is an `Err`, which is a 500.
/// The distinction matters: a permissions problem must not look like a response that was never
/// stored.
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

/// Delete a record. `Ok(false)` means there was nothing to delete.
async fn remove_record(id: &str) -> Result<bool, String> {
    let path = record_path(id);
    match tokio::task::spawn_blocking(move || std::fs::remove_file(&path)).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("the delete task failed: {error}")),
    }
}
