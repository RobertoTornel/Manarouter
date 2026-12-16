//! The shared local-file plumbing behind the relay's OpenAI-shaped local surfaces.
//!
//! The batch, vector-store, eval, job, upload and stored-response modules each keep their API
//! objects as files under the state directory, and several of them carried their own copy of the
//! same primitives: the id check that stands between a URL and a path, the temp-file-and-rename
//! write, the JSON body reader and the cursor-paginated list page. This module is the copies that
//! were byte-identical, once. Where a module's copy differed — a stricter id list, an fsync before
//! the rename, an error text of its own — that copy stayed local, because the difference is the
//! module's own contract. It is deliberately *not* in `mr-core`: every one of its callers is a
//! relay route, and a shared crate would let non-relay code grow a dependency on the relay's
//! state-directory layout.

use std::path::{Path, PathBuf};

use axum::body::Body as AxumBody;
use axum::http::StatusCode;
use serde_json::Value;

use crate::batch::Refusal;

/// Authenticates a local API request before its handler starts reading the body.
pub struct Authorized(pub(crate) crate::state::AuthOutcome);

impl axum::extract::FromRequestParts<crate::server::AppState> for Authorized {
    type Rejection = axum::response::Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &crate::server::AppState,
    ) -> Result<Self, Self::Rejection> {
        crate::server::authorize_request(app, &parts.headers).map(Self)
    }
}

pub(crate) fn json_result(result: Result<Value, Refusal>) -> axum::response::Response {
    match result {
        Ok(value) => crate::server::json_response(StatusCode::OK, value),
        Err(refusal) => refusal.into_response(),
    }
}

/// The longest id any local surface will turn into a file name.
///
/// Every surface that validates ids uses the same bound, so the bound lives here rather than being
/// restated per module.
const MAX_ID_BYTES: usize = 128;

// --- The id boundary ------------------------------------------------------------------------

/// Whether an id may become a file name.
///
/// **This is a security boundary.** Ids arrive from URL paths and from upstream response bodies, and
/// this module's callers join them to the state directory. Only ASCII alphanumerics and `-`, `_`, `.`
/// are accepted, and the length is bounded, so no id can contain a separator, a parent reference, a
/// drive letter or an escape. A malformed id must be answered exactly like an id that names nothing:
/// distinguishing them would describe this relay's disk layout to a caller who has no business
/// knowing it.
///
/// `.` and `..` are rejected by name even though they are made only of allowed characters. A file
/// name that always ends in `.json` makes them harmless, but the check is shared with callers that
/// use the id as a *directory* name, where they are not.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

// --- Atomic writes --------------------------------------------------------------------------

/// Write a file atomically: a temporary file in the same directory, then a rename.
///
/// The rename is the commit. A reader either sees the whole file or none of it, never half of one,
/// and a crash leaves at most a `.tmp` file behind. The temporary name is per-write, so two writers
/// working in the same directory cannot collide on it; a rename that fails removes the temporary
/// again, because leaving it would accumulate junk and a failed cleanup is not worth reporting twice.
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
            // Leaving the temporary file behind would accumulate junk; failing to remove it is not
            // worth reporting twice, so it is ignored.
            let _ = std::fs::remove_file(&temporary);
            Err(error.to_string())
        }
    }
}

/// [`write_atomic`], off the async runtime's worker threads.
///
/// A record can be megabytes; writing one inside an async task would block a thread the interactive
/// request path shares. `spawn_blocking` moves it to the blocking pool, which is what that pool
/// exists for.
pub(crate) async fn write_atomic_async(path: PathBuf, bytes: Vec<u8>) -> Result<(), String> {
    match tokio::task::spawn_blocking(move || write_atomic(&path, &bytes)).await {
        Ok(result) => result,
        Err(error) => Err(format!("the write task failed: {error}")),
    }
}

// There is deliberately no shared `write_json_atomic`. The one module that had a serialize-then-
// write helper (`evals`) fsyncs the temporary file before the rename — a durability policy the
// batch and response writers do not share — and the batch lane serialises with its own fallback
// (`json_bytes` never fails; it degrades to `{}`) that an error-returning helper would change.
// Serialize-then-write stays with the module that owns the policy.

// --- Reads ----------------------------------------------------------------------------------

// There is deliberately no shared `read_json_async` here. The one module that had one (`evals`)
// reports failures with its own wording ("could not read the eval store: …"), and no other module
// shares that exact text, so a generic copy would change the error messages clients see on a broken
// store. Per-module readers stay per-module.

// --- Request bodies -------------------------------------------------------------------------

/// Buffer a request body up to `max` bytes, with this relay's error envelope.
///
/// The read happens here rather than by an extractor so that authentication and id validation
/// happen before a byte of the body is buffered. A body past `max` is a 413, and one that cannot be
/// read at all is a 400; both come back as the relay's error envelope instead of the extractor's
/// plain-text rejection.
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

/// Buffer a JSON request body and parse it, with this relay's error envelope.
///
/// An empty body parses as `null`: several of these surfaces accept an empty or absent body as
/// "all defaults", and the callers that require an object say so themselves, with a message that
/// names the surface.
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

// --- Cursor pagination ----------------------------------------------------------------------

/// Page an already-sorted item list the way OpenAI's list endpoints do.
///
/// `items` must already be in the order the page is served in — every caller sorts by
/// newest-first-then-id. `start` is the index the page begins at: callers that take an `after`
/// cursor compute it themselves (one past the cursor's position), because what an unknown or
/// malformed cursor means differs by surface — the batch lane ignores one, the vector stores refuse
/// it with a message that names it — and that refusal is part of each surface's contract. The page
/// is the next `limit` items; `has_more` says whether at least one more exists after them.
pub(crate) fn page<T>(items: &[T], start: usize, limit: usize) -> Page<'_, T> {
    let page: Vec<&T> = items.iter().skip(start).take(limit).collect();
    let has_more = items.len() > start + page.len();
    Page {
        items: page,
        has_more,
    }
}

/// One page of a cursor-paginated list, as [`page`] returns it.
///
/// `first_id` and `last_id` are left to the caller, because each surface reads the id out of its own
/// item shape (`meta.id` for the batch lane, a JSON field for the vector stores) and an empty page is
/// `null` in every envelope.
pub(crate) struct Page<'a, T> {
    /// The items of this page, in serving order.
    pub items: Vec<&'a T>,
    /// Whether at least one more item exists after this page.
    pub has_more: bool,
}
