use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path as RoutePath, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use crate::batch::MAX_FILE_BYTES;
use crate::local_api::{now_seconds, valid_id, Authorized, Refusal};
use crate::server::{json_response, AppState};

pub const MAX_UPLOAD_BYTES: usize = MAX_FILE_BYTES;

const UPLOAD_TTL_SECONDS: u64 = 24 * 60 * 60;

const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;

const MAX_FILENAME_BYTES: usize = 1024;

const MAX_PURPOSE_BYTES: usize = 64;

const LOCK_SHARDS: usize = 64;

pub(crate) const MULTIPART_OVERHEAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UploadStatus {
    Pending,
    Completed,
    Cancelled,
}

impl UploadStatus {
    fn as_str(self) -> &'static str {
        match self {
            UploadStatus::Pending => "pending",
            UploadStatus::Completed => "completed",
            UploadStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartRecord {
    id: String,
    sequence: u64,
    bytes: u64,
    created_at: u64,
}

impl PartRecord {
    fn view(&self, upload_id: &str) -> Value {
        json!({
            "id": self.id,
            "object": "upload.part",
            "created_at": self.created_at,
            "upload_id": upload_id,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UploadRecord {
    id: String,
    bytes: u64,
    created_at: u64,
    expires_at: u64,
    filename: String,
    purpose: String,
    status: UploadStatus,
    next_sequence: u64,
    parts: Vec<PartRecord>,
}

impl UploadRecord {
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "object": "upload",
            "bytes": self.bytes,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "filename": self.filename,
            "purpose": self.purpose,
            "status": self.status.as_str(),
        })
    }
}

fn uploads_root() -> PathBuf {
    mr_core::config::state_dir().join("uploads")
}

fn upload_dir(id: &str) -> PathBuf {
    uploads_root().join(id)
}

fn record_path(id: &str) -> PathBuf {
    upload_dir(id).join("upload.json")
}

fn part_path(id: &str, sequence: u64) -> PathBuf {
    upload_dir(id).join(format!("part-{sequence:012}.bin"))
}

fn bad_request(message: impl Into<String>) -> Refusal {
    Refusal::bad_request("invalid_request_error", message)
}

fn internal(message: impl Into<String>) -> Refusal {
    Refusal::internal(message)
}

fn no_such_upload(id: &str) -> Refusal {
    Refusal::not_found("upload", id)
}

fn expired_upload(id: &str, expires_at: u64) -> Refusal {
    Refusal::with_status(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        format!(
            "upload \"{id}\" expired at {expires_at} and its parts have been deleted; start a new upload"
        ),
    )
}

async fn load_record(id: &str) -> Result<Option<UploadRecord>, Refusal> {
    let bytes = match tokio::fs::read(record_path(id)).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(internal(format!(
                "the record for upload \"{id}\" could not be read: {error}"
            )))
        }
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|error| {
        internal(format!(
            "the record for upload \"{id}\" is not valid JSON: {error}"
        ))
    })
}

async fn load_live(id: &str) -> Result<UploadRecord, Refusal> {
    let Some(record) = load_record(id).await? else {
        return Err(no_such_upload(id));
    };
    if now_seconds() >= record.expires_at {
        remove_upload_dir(id).await;
        return Err(expired_upload(id, record.expires_at));
    }
    Ok(record)
}

async fn write_record(record: &UploadRecord) -> Result<(), String> {
    let dir = upload_dir(&record.id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    let temp = dir.join(format!(".upload-{}.tmp", mr_core::ids::new_id()));
    tokio::fs::write(&temp, &bytes)
        .await
        .map_err(|error| error.to_string())?;
    match tokio::fs::rename(&temp, record_path(&record.id)).await {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = tokio::fs::remove_file(&temp).await;
            Err(error.to_string())
        }
    }
}

async fn remove_upload_dir(id: &str) {
    match tokio::fs::remove_dir_all(upload_dir(id)).await {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(upload = %id, %error, "an expired upload's directory could not be removed");
        }
    }
}

async fn delete_part_files(id: &str) {
    let dir = upload_dir(id);
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(upload = %id, %error, "an upload's parts could not be listed");
            return;
        }
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                if entry.file_name() == OsStr::new("upload.json") {
                    continue;
                }
                if let Err(error) = tokio::fs::remove_file(entry.path()).await {
                    tracing::warn!(upload = %id, %error, "an upload's part could not be removed");
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(upload = %id, %error, "an upload's parts could not be listed");
                break;
            }
        }
    }
}

fn upload_lock(id: &str) -> &'static tokio::sync::Mutex<()> {
    static SHARDS: OnceLock<[tokio::sync::Mutex<()>; LOCK_SHARDS]> = OnceLock::new();
    let shards = SHARDS.get_or_init(|| std::array::from_fn(|_| tokio::sync::Mutex::new(())));
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    &shards[(hasher.finish() as usize) % LOCK_SHARDS]
}

#[derive(Debug, Deserialize)]
struct CreateUploadRequest {
    filename: String,
    #[serde(default)]
    purpose: Option<String>,
    bytes: u64,
}

#[derive(Debug, Deserialize)]
struct CompleteUploadRequest {
    #[serde(default)]
    part_ids: Option<Vec<String>>,
}

async fn read_json<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Refusal> {
    let bytes = axum::body::to_bytes(request.into_body(), MAX_JSON_BODY_BYTES)
        .await
        .map_err(|error| bad_request(format!("the request body could not be read: {error}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| bad_request(format!("the request body is not valid JSON: {error}")))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/uploads", post(create_upload))
        .route("/v1/uploads/{id}/parts", post(add_part))
        .route("/v1/uploads/{id}/complete", post(complete_upload))
        .route("/v1/uploads/{id}/cancel", post(cancel_upload))
        .layer(DefaultBodyLimit::max(
            MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD_BYTES,
        ))
}

pub async fn create_upload(_: Authorized, request: Request) -> Response {
    let body = match read_json::<CreateUploadRequest>(request).await {
        Ok(body) => body,
        Err(refusal) => return refusal.into_response(),
    };
    let filename = body.filename.trim().to_owned();
    if filename.is_empty() {
        return bad_request("filename must not be empty").into_response();
    }
    if filename.len() > MAX_FILENAME_BYTES {
        return bad_request(format!(
            "filename is longer than the {MAX_FILENAME_BYTES}-byte limit"
        ))
        .into_response();
    }
    let purpose = body
        .purpose
        .map(|purpose| purpose.trim().to_owned())
        .unwrap_or_else(|| "batch".to_owned());
    if purpose.is_empty() || purpose.len() > MAX_PURPOSE_BYTES {
        return bad_request(format!(
            "purpose must be between 1 and {MAX_PURPOSE_BYTES} bytes"
        ))
        .into_response();
    }
    if body.bytes > MAX_UPLOAD_BYTES as u64 {
        return bad_request(format!(
            "this upload declares {} bytes, over the {MAX_UPLOAD_BYTES}-byte limit for one file",
            body.bytes
        ))
        .into_response();
    }
    let created_at = now_seconds();
    let record = UploadRecord {
        id: format!("upload_{}", mr_core::ids::new_id()),
        bytes: body.bytes,
        created_at,
        expires_at: created_at + UPLOAD_TTL_SECONDS,
        filename,
        purpose,
        status: UploadStatus::Pending,
        next_sequence: 0,
        parts: Vec::new(),
    };
    if let Err(error) = write_record(&record).await {
        return internal(format!("the upload could not be created: {error}")).into_response();
    }
    json_response(StatusCode::OK, record.view())
}

pub async fn add_part(
    RoutePath(id): RoutePath<String>,
    _: Authorized,
    request: Request,
) -> Response {
    if !valid_id(&id) {
        return no_such_upload(&id).into_response();
    }
    crate::local_api::json_result(add_part_inner(&id, request).await)
}

fn require_pending(record: &UploadRecord, id: &str) -> Result<(), Refusal> {
    match record.status {
        UploadStatus::Pending => Ok(()),
        UploadStatus::Completed => Err(bad_request(format!(
            "upload \"{id}\" is complete; no more parts may be added"
        ))),
        UploadStatus::Cancelled => Err(bad_request(format!(
            "upload \"{id}\" was cancelled; no more parts may be added"
        ))),
    }
}

async fn add_part_inner(id: &str, request: Request) -> Result<Value, Refusal> {
    let snapshot = load_live(id).await?;
    require_pending(&snapshot, id)?;
    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(|error| bad_request(format!("the part form could not be read: {error}")))?;
    let (temp, bytes) = stream_part(&mut form, &snapshot).await?;
    let lock = upload_lock(id);
    let _guard = lock.lock().await;
    let committed = commit_part(id, &temp, bytes).await;
    if committed.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    committed
}

async fn commit_part(id: &str, temp: &Path, bytes: u64) -> Result<Value, Refusal> {
    let mut record = load_live(id).await?;
    require_pending(&record, id)?;
    let arrived = record
        .parts
        .iter()
        .map(|part| part.bytes)
        .fold(bytes, u64::saturating_add);
    if arrived > record.bytes {
        return Err(bad_request(format!(
            "this upload declared {} bytes, but the parts received so far would total {arrived}",
            record.bytes
        )));
    }
    if arrived > MAX_UPLOAD_BYTES as u64 {
        return Err(bad_request(format!(
            "this part would put the upload over the {MAX_UPLOAD_BYTES}-byte limit for one file"
        )));
    }
    let sequence = record.next_sequence;
    let path = part_path(id, sequence);
    if let Err(error) = tokio::fs::rename(temp, &path).await {
        let _ = tokio::fs::remove_file(temp).await;
        return Err(internal(format!("the part could not be stored: {error}")));
    }
    let part = PartRecord {
        id: format!("part_{}", mr_core::ids::new_id()),
        sequence,
        bytes,
        created_at: now_seconds(),
    };
    record.next_sequence += 1;
    record.parts.push(part.clone());
    if let Err(error) = write_record(&record).await {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(internal(format!(
            "the part was stored but its record could not be written: {error}"
        )));
    }
    Ok(part.view(id))
}

async fn stream_part(
    form: &mut Multipart,
    record: &UploadRecord,
) -> Result<(PathBuf, u64), Refusal> {
    let mut temp: Option<PathBuf> = None;
    let outcome = stream_into_temp(form, record, &mut temp).await;
    match outcome {
        Ok(bytes) => match temp {
            Some(path) => Ok((path, bytes)),
            None => Err(internal("the part was stored without a temporary path")),
        },
        Err(error) => {
            if let Some(path) = temp {
                let _ = tokio::fs::remove_file(path).await;
            }
            Err(error)
        }
    }
}

async fn stream_into_temp(
    form: &mut Multipart,
    record: &UploadRecord,
    temp: &mut Option<PathBuf>,
) -> Result<u64, Refusal> {
    while let Some(mut field) = form
        .next_field()
        .await
        .map_err(|error| bad_request(format!("the part form could not be read: {error}")))?
    {
        if field.name() != Some("data") {
            continue;
        }
        let path = upload_dir(&record.id).join(format!(
            ".part-{:012}-{}.tmp",
            record.next_sequence,
            mr_core::ids::new_id()
        ));
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(|error| internal(format!("the part could not be stored: {error}")))?;
        *temp = Some(path);
        let uploaded_so_far: u64 = record.parts.iter().map(|part| part.bytes).sum();
        let mut part_bytes = 0u64;
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|error| bad_request(format!("the part data could not be read: {error}")))?
        {
            let arrived = uploaded_so_far
                .saturating_add(part_bytes)
                .saturating_add(chunk.len() as u64);
            if arrived > record.bytes {
                return Err(bad_request(format!(
                    "this upload declared {} bytes, but the parts received so far would total {arrived}",
                    record.bytes
                )));
            }
            if arrived > MAX_UPLOAD_BYTES as u64 {
                return Err(bad_request(format!(
                    "this part would put the upload over the {MAX_UPLOAD_BYTES}-byte limit for one file"
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|error| internal(format!("the part could not be stored: {error}")))?;
            part_bytes = part_bytes.saturating_add(chunk.len() as u64);
        }
        file.flush()
            .await
            .map_err(|error| internal(format!("the part could not be stored: {error}")))?;
        return Ok(part_bytes);
    }
    Err(bad_request("the part form must contain a \"data\" part"))
}

pub async fn complete_upload(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
    request: Request,
) -> Response {
    if !valid_id(&id) {
        return no_such_upload(&id).into_response();
    }
    let body = match read_json::<CompleteUploadRequest>(request).await {
        Ok(body) => body,
        Err(refusal) => return refusal.into_response(),
    };
    let lock = upload_lock(&id);
    let _guard = lock.lock().await;
    crate::local_api::json_result(complete_locked(&app, &id, body).await)
}

async fn complete_locked(
    app: &AppState,
    id: &str,
    body: CompleteUploadRequest,
) -> Result<Value, Refusal> {
    let record = load_live(id).await?;
    match record.status {
        UploadStatus::Pending => {}
        UploadStatus::Completed => {
            return Err(bad_request(format!("upload \"{id}\" is already complete")))
        }
        UploadStatus::Cancelled => {
            return Err(bad_request(format!(
                "upload \"{id}\" was cancelled and cannot be completed"
            )))
        }
    }
    let selected = match body.part_ids {
        None => record.parts.clone(),
        Some(part_ids) if part_ids.is_empty() => record.parts.clone(),
        Some(part_ids) => {
            let mut seen = std::collections::HashSet::with_capacity(part_ids.len());
            let mut selected = Vec::with_capacity(part_ids.len());
            for part_id in part_ids {
                if !seen.insert(part_id.clone()) {
                    return Err(bad_request(format!(
                        "part \"{part_id}\" was listed more than once"
                    )));
                }
                match record.parts.iter().find(|part| part.id == part_id) {
                    Some(part) => selected.push(part.clone()),
                    None => {
                        return Err(bad_request(format!(
                            "part \"{part_id}\" does not belong to upload \"{id}\""
                        )))
                    }
                }
            }
            selected
        }
    };
    let selected_bytes: u64 = selected
        .iter()
        .try_fold(0u64, |acc, p| acc.checked_add(p.bytes))
        .ok_or_else(|| bad_request("the selected parts exceed the upload size limit"))?;
    if selected_bytes > MAX_UPLOAD_BYTES as u64 {
        return Err(bad_request(format!(
            "the selected parts total {selected_bytes} bytes, over the {MAX_UPLOAD_BYTES}-byte limit"
        )));
    }
    let assembled = assemble(id, &selected).await?;
    let file = app
        .batch
        .put_file(
            assembled,
            Some(record.filename.clone()),
            Some(record.purpose.clone()),
        )
        .await?;
    let mut record = record;
    record.status = UploadStatus::Completed;
    if let Err(error) = write_record(&record).await {
        return Err(internal(format!(
            "the file was stored but the upload record could not be updated: {error}"
        )));
    }
    delete_part_files(id).await;
    Ok(file)
}

async fn assemble(id: &str, parts: &[PartRecord]) -> Result<Vec<u8>, Refusal> {
    if parts.is_empty() {
        return Ok(Vec::new());
    }
    let dir = upload_dir(id);
    let path = dir.join(format!(".assembled-{}.tmp", mr_core::ids::new_id()));
    let bytes = match assemble_into(id, parts, &path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };
    if let Err(error) = tokio::fs::remove_file(&path).await {
        tracing::warn!(upload = %id, %error, "an assembled upload could not be removed");
    }
    Ok(bytes)
}

async fn assemble_into(id: &str, parts: &[PartRecord], path: &Path) -> Result<Vec<u8>, Refusal> {
    let mut output = tokio::fs::File::create(path)
        .await
        .map_err(|error| internal(format!("the upload could not be assembled: {error}")))?;
    let mut total = 0u64;
    for part in parts {
        let part_path = part_path(id, part.sequence);
        let mut input = tokio::fs::File::open(&part_path).await.map_err(|error| {
            internal(format!("part \"{}\" could not be read: {error}", part.id))
        })?;
        total += tokio::io::copy(&mut input, &mut output)
            .await
            .map_err(|error| internal(format!("the upload could not be assembled: {error}")))?;
    }
    output
        .flush()
        .await
        .map_err(|error| internal(format!("the upload could not be assembled: {error}")))?;
    drop(output);
    let expected: u64 = parts.iter().map(|part| part.bytes).sum();
    if total != expected {
        return Err(internal(format!(
            "the parts of upload \"{id}\" total {total} bytes on disk but {} in its record",
            expected
        )));
    }
    tokio::fs::read(path)
        .await
        .map_err(|error| internal(format!("the upload could not be read back: {error}")))
}

pub async fn cancel_upload(RoutePath(id): RoutePath<String>, _: Authorized) -> Response {
    if !valid_id(&id) {
        return no_such_upload(&id).into_response();
    }
    let lock = upload_lock(&id);
    let _guard = lock.lock().await;
    crate::local_api::json_result(cancel_locked(&id).await)
}

async fn cancel_locked(id: &str) -> Result<Value, Refusal> {
    let mut record = load_live(id).await?;
    match record.status {
        UploadStatus::Cancelled => return Ok(record.view()),
        UploadStatus::Completed => {
            return Err(bad_request(format!(
                "upload \"{id}\" is complete; it cannot be cancelled"
            )))
        }
        UploadStatus::Pending => {}
    }
    record.status = UploadStatus::Cancelled;
    if let Err(error) = write_record(&record).await {
        return Err(internal(format!(
            "the upload could not be cancelled: {error}"
        )));
    }
    delete_part_files(id).await;
    Ok(record.view())
}
