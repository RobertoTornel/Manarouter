//! The evals surface.
//!
//! An eval is a stored definition: a name, a data-source description, the criteria an answer is
//! graded against, and free-form metadata. A run is one execution of that definition over a list of
//! items. The run is synchronous: by the time `POST /v1/evals/{id}/runs` answers, every item has
//! been sent to the model under test through this relay's own request path, every answer has been
//! graded, and the finished run has been written to disk.
//!
//! ## Routes
//!
//! - `POST /v1/evals` creates a definition.
//! - `GET /v1/evals/{id}` returns it.
//! - `POST /v1/evals/{id}/runs` executes a run and returns the finished run.
//! - `GET /v1/evals/{id}/runs/{run_id}` returns a stored run.
//!
//! ## Where the model comes from
//!
//! The spec's run body carries no model, and this router does not invent one. Each item names its
//! model in `item["model"]`; when an item does not, the eval's `metadata.model` is used. If neither
//! names a model the whole run is refused with a `400` that says both places, rather than sending
//! an item to an arbitrary default.
//!
//! ## What is graded
//!
//! Two criterion types are implemented:
//!
//! - `string_check` compares a rendered template against a fixed reference (`eq`, `ne`, `like`,
//!   `ilike`).
//! - `label_model` asks a grader model to label the rendered input, and passes when the label the
//!   grader names is one of `passing_labels`.
//!
//! A criterion type this router does not implement is refused at run time with a `400` naming the
//! type and the two types above. Creation accepts the criteria as written so a definition can be
//! stored before its criteria are runnable; the run is where an unsupported type has to be caught,
//! because that is where grading would otherwise silently pass or silently fail an item.
//!
//! ## Storage
//!
//! Definitions live at `<state_dir>/evals/<eval_id>.json`; runs live at
//! `<state_dir>/evals/<eval_id>/runs/<run_id>.json`. Every write goes to a temporary file in the
//! same directory and is then renamed into place, so a reader never sees half a record and a
//! restart finds exactly the records that were completed. The state directory is the one
//! `mr_core::config::state_dir()` names, so the eval store moves with the rest of the relay's
//! state.
//!
//! Ids arrive in a URL, so every one is checked against `[A-Za-z0-9_-]{1,128}` before it is joined
//! to a path. That check is a security boundary, not a formatting nicety: without it a request
//! could walk out of the eval directory with `..` or a separator.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Path as RoutePath, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use rand::RngCore;
use serde_json::{json, Value};

use crate::batch::Refusal;
use crate::server::{authorize_request, dispatch_internal, json_response, AppState};

/// The largest response body this module will read from an upstream.
///
/// A grading answer is a sentence, and an item's answer is a chat completion, so eight mebibytes is
/// far past anything legitimate. The cap exists because the relay reads the body into memory before
/// it can parse it, and an upstream that streams forever must not be able to exhaust the process.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// The eval routes, ready to be merged into the relay's router.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/evals", post(create_eval))
        .route("/v1/evals/{id}", get(retrieve_eval))
        .route("/v1/evals/{id}/runs", post(create_run))
        .route("/v1/evals/{id}/runs/{run_id}", get(retrieve_run))
}

// -------------------------------------------------------------------------------------------
// Handlers
// -------------------------------------------------------------------------------------------

async fn create_eval(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(denied) = authorize_request(&app, &headers) {
        return denied;
    }
    match create_eval_inner(&body).await {
        Ok(eval) => json_response(StatusCode::OK, eval),
        Err(refusal) => refusal.into_response(),
    }
}

async fn retrieve_eval(
    State(app): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<String>,
) -> Response {
    if let Err(denied) = authorize_request(&app, &headers) {
        return denied;
    }
    match load_eval(&id).await {
        Ok(eval) => json_response(StatusCode::OK, eval),
        Err(refusal) => refusal.into_response(),
    }
}

async fn create_run(
    State(app): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<String>,
    body: Bytes,
) -> Response {
    // The run makes one model call per item — and one more per label criterion — as this client.
    // The key's scopes and quota apply to those calls, so the outcome is kept and handed to the
    // dispatch path rather than checked and discarded.
    let auth = match authorize_request(&app, &headers) {
        Ok(auth) => auth,
        Err(denied) => return denied,
    };
    match create_run_inner(&app, &auth, &id, &body).await {
        Ok(run) => json_response(StatusCode::OK, run),
        Err(refusal) => refusal.into_response(),
    }
}

async fn retrieve_run(
    State(app): State<AppState>,
    headers: HeaderMap,
    RoutePath((id, run_id)): RoutePath<(String, String)>,
) -> Response {
    if let Err(denied) = authorize_request(&app, &headers) {
        return denied;
    }
    match retrieve_run_inner(&id, &run_id).await {
        Ok(run) => json_response(StatusCode::OK, run),
        Err(refusal) => refusal.into_response(),
    }
}

// -------------------------------------------------------------------------------------------
// Definitions
// -------------------------------------------------------------------------------------------

async fn create_eval_inner(body: &[u8]) -> Result<Value, Refusal> {
    let request = parse_object(body, "eval")?;
    let name = required_str(&request, "name", "the eval body")?.to_owned();

    let data_source_config = request
        .get("data_source_config")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| {
            Refusal::bad_request(
                "invalid_request_error",
                "the eval body needs a \"data_source_config\" object",
            )
        })?;

    let testing_criteria = request
        .get("testing_criteria")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Refusal::bad_request(
                "invalid_request_error",
                "the eval body needs a \"testing_criteria\" array",
            )
        })?;
    for (index, criterion) in testing_criteria.iter().enumerate() {
        if !criterion.is_object() {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!("testing_criteria[{index}] must be a JSON object"),
            ));
        }
    }

    let metadata = match request.get("metadata") {
        Some(value) if value.is_object() => value.clone(),
        None => json!({}),
        Some(_) => {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                "the eval body's \"metadata\" must be a JSON object",
            ))
        }
    };

    let id = new_id("eval_");
    let path = storage_root().join(format!("{id}.json"));
    let eval = json!({
        "id": id,
        "object": "eval",
        "created_at": now_seconds(),
        "name": name,
        "data_source_config": data_source_config,
        "testing_criteria": testing_criteria,
        "metadata": metadata,
    });
    write_json_async(path, eval.clone())
        .await
        .map_err(Refusal::internal)?;
    Ok(eval)
}

async fn load_eval(id: &str) -> Result<Value, Refusal> {
    if !valid_id(id) {
        return Err(Refusal::not_found("eval", id));
    }
    let path = storage_root().join(format!("{id}.json"));
    read_json_async(path)
        .await
        .map_err(Refusal::internal)?
        .ok_or_else(|| Refusal::not_found("eval", id))
}

// -------------------------------------------------------------------------------------------
// Runs
// -------------------------------------------------------------------------------------------

async fn create_run_inner(
    app: &AppState,
    auth: &crate::state::AuthOutcome,
    eval_id: &str,
    body: &[u8],
) -> Result<Value, Refusal> {
    let eval = load_eval(eval_id).await?;
    let request = parse_object(body, "eval run")?;
    validate_run_envelope(&request)?;

    // Criteria are parsed before any item is sent, so an unsupported criterion type refuses the
    // whole run instead of leaving a half-graded run behind.
    let criteria = parse_criteria(&eval)?;
    let items = load_run_items(app, &request).await?;

    // Every item's model is resolved before the first upstream call for the same reason: a run
    // that cannot name a model should not have called one for the items before it.
    let mut models = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        models.push(resolve_model(item, &eval, index)?);
    }

    // The chat body for each item is built before the run starts, so a malformed item is a `400`
    // on the request rather than an "errored" result that blames the model for the client's body.
    let mut messages = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        messages.push(messages_for_item(item).map_err(|message| {
            Refusal::bad_request(
                "invalid_request_error",
                format!("item {index} cannot be sent to a model: {message}"),
            )
        })?);
    }

    let (counts, results, usage) =
        match execute_run(app, auth, &items, &messages, &models, &criteria).await {
            Ok(run) => run,
            // The key itself was refused — its scope or its quota. The run stops with the refusal as
            // its answer: no storage was written, no counts were faked, and the client learns the
            // run never happened rather than finding every row "errored".
            Err((status, code, message)) => {
                return Err(Refusal::with_status(status, code, message))
            }
        };

    // The run body carries no model, so the run names the first item's resolved model. Items may
    // name different models; `per_model_usage` is where that shows.
    let run_model = models
        .first()
        .cloned()
        .or_else(|| {
            eval.pointer("/metadata/model")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let run_id = new_id("evalrun_");
    let path = storage_root()
        .join(eval_id)
        .join("runs")
        .join(format!("{run_id}.json"));
    let run = json!({
        "id": run_id,
        "object": "eval.run",
        "created_at": now_seconds(),
        "eval_id": eval_id,
        "status": "completed",
        "model": run_model,
        "result_counts": {
            "total": counts.total,
            "passed": counts.passed,
            "failed": counts.failed,
            "errored": counts.errored,
        },
        "per_model_usage": usage_json(&usage),
        "results": results,
        "error": Value::Null,
    });
    write_json_async(path, run.clone())
        .await
        .map_err(Refusal::internal)?;
    Ok(run)
}

async fn retrieve_run_inner(eval_id: &str, run_id: &str) -> Result<Value, Refusal> {
    // The eval has to exist before its run can: a run id under an unknown eval is a 404 for the
    // eval, not a run that happens to be missing.
    load_eval(eval_id).await?;
    if !valid_id(run_id) {
        return Err(Refusal::not_found("eval run", run_id));
    }
    let path = storage_root()
        .join(eval_id)
        .join("runs")
        .join(format!("{run_id}.json"));
    read_json_async(path)
        .await
        .map_err(Refusal::internal)?
        .ok_or_else(|| Refusal::not_found("eval run", run_id))
}

fn validate_run_envelope(request: &Value) -> Result<(), Refusal> {
    if let Some(name) = request.get("name") {
        if !name.is_string() {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                "the eval run body's \"name\" must be a string",
            ));
        }
    }
    if let Some(metadata) = request.get("metadata") {
        if !metadata.is_object() {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                "the eval run body's \"metadata\" must be a JSON object",
            ));
        }
    }
    Ok(())
}

async fn load_run_items(app: &AppState, request: &Value) -> Result<Vec<Value>, Refusal> {
    let data_source = request
        .get("data_source")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            Refusal::bad_request(
                "invalid_request_error",
                "the eval run body needs a \"data_source\" object",
            )
        })?;

    match data_source.get("type").and_then(Value::as_str) {
        Some("jsonl") => {}
        Some(other) => {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                "data source type \"{other}\" is not supported; this router implements \"jsonl\""
            ),
            ))
        }
        None => {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                "the eval run body's \"data_source.type\" must be \"jsonl\"",
            ))
        }
    }

    let source = data_source
        .get("source")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            Refusal::bad_request(
                "invalid_request_error",
                "the eval run body needs a \"data_source.source\" object",
            )
        })?;

    match source.get("type").and_then(Value::as_str) {
        Some("file_content") => {
            let content = source
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    Refusal::bad_request(
                        "invalid_request_error",
                        "a \"file_content\" source needs a \"content\" array",
                    )
                })?;
            let mut items = Vec::with_capacity(content.len());
            for (index, item) in content.iter().enumerate() {
                if !item.is_object() {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!("data_source.source.content[{index}] must be a JSON object"),
                    ));
                }
                items.push(item.clone());
            }
            Ok(items)
        }
        Some("file_id") => {
            let file_id = source.get("id").and_then(Value::as_str).ok_or_else(|| {
                Refusal::bad_request(
                    "invalid_request_error",
                    "a \"file_id\" source needs a string \"id\"",
                )
            })?;
            if !valid_id(file_id) {
                return Err(Refusal::not_found("file", file_id));
            }
            let bytes = read_batch_file(app, file_id).await?;
            parse_jsonl(&bytes)
        }
        Some(other) => Err(Refusal::bad_request(
            "invalid_request_error",
            format!(
                "data source source type \"{other}\" is not supported; this router implements \
                 \"file_id\" and \"file_content\""
            ),
        )),
        None => Err(Refusal::bad_request(
            "invalid_request_error",
            "the eval run body's \"data_source.source.type\" must be \"file_id\" or \
             \"file_content\"",
        )),
    }
}

/// Read the bytes of a batch-lane file.
///
/// The batch lane documents its bytes at `<state_dir>/batches/files/<file_id>.jsonl` (`batch.rs`),
/// and startup opens the lane at `<state_dir>/batches` (`startup.rs`), so that is the layout this
/// reads. `BatchLane::file_bytes` is private, and this module deliberately does not reach into the
/// lane for it; the lane's own root is tried first so a lane opened at another root still works,
/// and the documented state-directory path is the fallback.
async fn read_batch_file(app: &AppState, file_id: &str) -> Result<Vec<u8>, Refusal> {
    let name = format!("{file_id}.jsonl");
    let lane_path = app.batch.root().join("files").join(&name);
    let documented_path = mr_core::config::state_dir()
        .join("batches")
        .join("files")
        .join(&name);

    let mut candidates = vec![lane_path];
    if documented_path != candidates[0] {
        candidates.push(documented_path);
    }

    for path in candidates {
        let read = tokio::task::spawn_blocking(move || {
            // A deleted file keeps its bytes on disk (a batch may still need them to resume) but
            // is hidden from the API, so its record is consulted before its bytes are served.
            let deleted = std::fs::read(path.with_extension("json"))
                .ok()
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                .and_then(|meta| meta.get("deleted").and_then(Value::as_bool))
                .unwrap_or(false);
            if deleted {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            std::fs::read(&path)
        })
        .await
        .map_err(|error| Refusal::internal(format!("the file read task failed: {error}")))?;
        match read {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(Refusal::internal(format!(
                    "could not read file \"{file_id}\": {error}"
                )))
            }
        }
    }
    Err(Refusal::not_found("file", file_id))
}

fn parse_jsonl(bytes: &[u8]) -> Result<Vec<Value>, Refusal> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("the eval data file is not UTF-8: {error}"),
        )
    })?;
    let mut items = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let item: Value = serde_json::from_str(line).map_err(|error| {
            Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} of the eval data file is not JSON: {error}",
                    index + 1
                ),
            )
        })?;
        if !item.is_object() {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} of the eval data file is not a JSON object",
                    index + 1
                ),
            ));
        }
        items.push(item);
    }
    Ok(items)
}

/// Resolve the model an item is sent to.
///
/// `item["model"]` wins over `eval.metadata.model`, because an item that names a model is asking
/// for that model specifically and the eval-level value is a default for items that do not. The
/// error names both places: the run body itself has no model field, so a caller who expected to
/// put one there needs to be told where this router looks.
fn resolve_model(item: &Value, eval: &Value, index: usize) -> Result<String, Refusal> {
    if let Some(model) = item.get("model").and_then(Value::as_str) {
        if !model.trim().is_empty() {
            return Ok(model.to_owned());
        }
    }
    if let Some(model) = eval.pointer("/metadata/model").and_then(Value::as_str) {
        if !model.trim().is_empty() {
            return Ok(model.to_owned());
        }
    }
    Err(Refusal::bad_request(
        "invalid_request_error",
        format!(
            "item {index} names no model: set \"model\" on the item or \"model\" under \
             eval.metadata; the run body carries no model of its own"
        ),
    ))
}

/// Build the chat body's `messages` for one item.
fn messages_for_item(item: &Value) -> Result<Value, String> {
    if let Some(messages) = item.get("messages") {
        if !messages.is_array() {
            return Err("item.messages must be an array of chat messages".to_owned());
        }
        return Ok(messages.clone());
    }
    match item.get("input") {
        Some(Value::String(text)) => Ok(json!([{"role": "user", "content": text}])),
        Some(Value::Array(messages)) => Ok(Value::Array(messages.clone())),
        Some(_) => Err("item.input must be a string or an array of chat messages".to_owned()),
        None => Err("the item has neither \"messages\" nor \"input\"".to_owned()),
    }
}

struct Counts {
    total: usize,
    passed: usize,
    failed: usize,
    errored: usize,
}

async fn execute_run(
    app: &AppState,
    auth: &crate::state::AuthOutcome,
    items: &[Value],
    messages: &[Value],
    models: &[String],
    criteria: &[Criterion],
) -> Result<(Counts, Vec<Value>, BTreeMap<String, Usage>), (StatusCode, &'static str, String)> {
    let mut usage = BTreeMap::new();
    let mut results = Vec::with_capacity(items.len());
    let mut passed = 0usize;
    let mut errored = 0usize;

    for (index, item) in items.iter().enumerate() {
        let model = &models[index];
        let item_id = new_id("evalitem_");
        // A model that was called appears in `per_model_usage` even when the upstream reports no
        // usage for it, so the table names every model the run touched.
        usage.entry(model.clone()).or_default();

        let body = json!({"model": model, "messages": &messages[index]});
        let response = dispatch_internal(
            app,
            Some(auth.clone()),
            Method::POST,
            "/v1/chat/completions",
            serde_json::to_vec(&body).unwrap_or_default(),
        )
        .await;
        let status = response.status();
        let bytes = match axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => {
                errored += 1;
                results.push(errored_entry(
                    item_id,
                    item,
                    "unreadable_response",
                    None,
                    format!("the model's response body could not be read: {error}"),
                ));
                continue;
            }
        };

        // A scope or quota refusal is a property of the key, not of the item: every later item
        // would be refused the same way, so the run stops and the refusal is the run's answer
        // rather than an "errored" row blaming the model for the client's key.
        if let Some(code) = key_refusal_code(status, &bytes) {
            let message = error_message(&bytes)
                .unwrap_or_else(|| format!("the model's upstream answered {status}"));
            return Err((status, code, message));
        }

        if !status.is_success() {
            let message = error_message(&bytes)
                .unwrap_or_else(|| format!("the model's upstream answered {status}"));
            errored += 1;
            results.push(errored_entry(
                item_id,
                item,
                "upstream_error",
                Some(status.as_u16()),
                message,
            ));
            continue;
        }

        let response_value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                errored += 1;
                results.push(errored_entry(
                    item_id,
                    item,
                    "invalid_response",
                    Some(status.as_u16()),
                    format!("the model's upstream answered with invalid JSON: {error}"),
                ));
                continue;
            }
        };
        record_usage(&mut usage, model, &response_value);

        let output = match assistant_text(&response_value) {
            Some(text) => text,
            None => {
                errored += 1;
                results.push(errored_entry(
                    item_id,
                    item,
                    "no_assistant_message",
                    Some(status.as_u16()),
                    "the model's upstream answered without an assistant message".to_owned(),
                ));
                continue;
            }
        };

        let mut criterion_results = Vec::with_capacity(criteria.len());
        let mut all_passed = true;
        for criterion in criteria {
            let result = grade(app, auth, criterion, &output, item, &mut usage).await;
            if result.get("passed").and_then(Value::as_bool) != Some(true) {
                all_passed = false;
            }
            criterion_results.push(result);
        }
        if all_passed {
            passed += 1;
        }

        results.push(json!({
            "id": item_id,
            "item": item,
            "sample": {"output": [{"role": "assistant", "content": output}]},
            "results": criterion_results,
        }));
    }

    let total = results.len();
    let failed = total.saturating_sub(passed + errored);
    Ok((
        Counts {
            total,
            passed,
            failed,
            errored,
        },
        results,
        usage,
    ))
}

/// The error code of a refusal from the internal dispatch that is the *client's key* being
/// refused, rather than the model or the upstream failing.
///
/// Those refusals — the key's scope, the key's spent quota — are the same for every item in the
/// run, so the run cannot succeed and should not keep calling. Everything else (a provider's own
/// 429, a 500, a bad request) is per-item and keeps the run going.
fn key_refusal_code(status: StatusCode, body: &[u8]) -> Option<&'static str> {
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/code")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?;
    match code.as_str() {
        "key_scope_refused" => Some("key_scope_refused"),
        "rate_limit_error" => Some("rate_limit_error"),
        _ => None,
    }
}

fn errored_entry(
    id: String,
    item: &Value,
    code: &str,
    status: Option<u16>,
    message: String,
) -> Value {
    let mut error = json!({"code": code, "message": message});
    if let Some(status) = status {
        error["status"] = json!(status);
    }
    json!({
        "id": id,
        "item": item,
        "sample": {"output": []},
        "results": [],
        "error": error,
    })
}

// -------------------------------------------------------------------------------------------
// Criteria
// -------------------------------------------------------------------------------------------

#[derive(Debug)]
enum Criterion {
    StringCheck(CheckCriterion),
    LabelModel(LabelCriterion),
}

#[derive(Debug)]
struct CheckCriterion {
    name: String,
    input: Vec<TemplatePart>,
    reference: String,
    operation: Operation,
}

#[derive(Debug)]
struct LabelCriterion {
    name: String,
    model: String,
    input: Vec<TemplatePart>,
    prompt: String,
    labels: Vec<String>,
    /// Lower-cased, so matching a label is case-insensitive.
    passing: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum Operation {
    Eq,
    Ne,
    Like,
    ILike,
}

impl Operation {
    fn compare(self, input: &str, reference: &str) -> bool {
        match self {
            Self::Eq => input == reference,
            Self::Ne => input != reference,
            Self::Like => input.contains(reference),
            Self::ILike => input.to_lowercase().contains(&reference.to_lowercase()),
        }
    }
}

fn parse_criteria(eval: &Value) -> Result<Vec<Criterion>, Refusal> {
    let criteria = eval
        .get("testing_criteria")
        .and_then(Value::as_array)
        .ok_or_else(|| Refusal::internal("the stored eval has no \"testing_criteria\" array"))?;
    criteria
        .iter()
        .enumerate()
        .map(|(index, criterion)| parse_criterion(criterion, index))
        .collect()
}

fn parse_criterion(value: &Value, index: usize) -> Result<Criterion, Refusal> {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("criterion {}", index + 1));
    let kind = value.get("type").and_then(Value::as_str).ok_or_else(|| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("testing criterion \"{name}\" has no string \"type\""),
        )
    })?;

    match kind {
        "string_check" => {
            let input = criterion_template(value, "input", &name)?;
            let reference = value
                .get("reference")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" of type \"string_check\" needs a string \
                             \"reference\""
                        ),
                    )
                })?
                .to_owned();
            let operation = match value.get("operation").and_then(Value::as_str) {
                Some("eq") => Operation::Eq,
                Some("ne") => Operation::Ne,
                Some("like") => Operation::Like,
                Some("ilike") => Operation::ILike,
                Some(other) => {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" has operation \"{other}\"; this router \
                             implements \"eq\", \"ne\", \"like\" and \"ilike\""
                        ),
                    ))
                }
                None => {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" of type \"string_check\" needs a string \
                             \"operation\""
                        ),
                    ))
                }
            };
            Ok(Criterion::StringCheck(CheckCriterion {
                name,
                input,
                reference,
                operation,
            }))
        }
        "label_model" => {
            let model = value
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.trim().is_empty())
                .ok_or_else(|| {
                    Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" of type \"label_model\" needs a \
                             non-empty string \"model\""
                        ),
                    )
                })?
                .to_owned();
            let input = criterion_template(value, "input", &name)?;
            let prompt = match value.get("prompt") {
                Some(Value::String(prompt)) => prompt.clone(),
                Some(_) => {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!("testing criterion \"{name}\" has a non-string \"prompt\""),
                    ))
                }
                None => String::new(),
            };
            let raw_labels = value
                .get("labels")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" of type \"label_model\" needs a \
                             \"labels\" array"
                        ),
                    )
                })?;
            let mut labels = Vec::with_capacity(raw_labels.len());
            for label in raw_labels {
                let label = label
                    .as_str()
                    .filter(|label| !label.is_empty())
                    .ok_or_else(|| {
                        Refusal::bad_request(
                            "invalid_request_error",
                            format!(
                                "testing criterion \"{name}\" has a label that is not a non-empty \
                             string"
                            ),
                        )
                    })?;
                labels.push(label.to_owned());
            }
            if labels.is_empty() {
                return Err(Refusal::bad_request(
                    "invalid_request_error",
                    format!(
                        "testing criterion \"{name}\" of type \"label_model\" needs at least one \
                         label"
                    ),
                ));
            }
            let label_set: BTreeSet<String> =
                labels.iter().map(|label| label.to_lowercase()).collect();
            let raw_passing = match value.get("passing_labels") {
                Some(Value::Array(passing)) => passing.clone(),
                Some(_) => {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!("testing criterion \"{name}\" has a non-array \"passing_labels\""),
                    ))
                }
                None => vec![Value::String("pass".to_owned())],
            };
            let mut passing = Vec::with_capacity(raw_passing.len());
            for label in &raw_passing {
                let label = label.as_str().ok_or_else(|| {
                    Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" has a passing label that is not a string"
                        ),
                    )
                })?;
                let lower = label.to_lowercase();
                if !label_set.contains(&lower) {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!(
                            "testing criterion \"{name}\" names passing label \"{label}\", which \
                             is not one of its labels"
                        ),
                    ));
                }
                passing.push(lower);
            }
            Ok(Criterion::LabelModel(LabelCriterion {
                name,
                model,
                input,
                prompt,
                labels,
                passing,
            }))
        }
        other => Err(Refusal::bad_request(
            "invalid_request_error",
            format!(
                "testing criterion type \"{other}\" is not supported by this router; it \
                 implements \"string_check\" and \"label_model\""
            ),
        )),
    }
}

fn criterion_template(
    value: &Value,
    key: &str,
    criterion_name: &str,
) -> Result<Vec<TemplatePart>, Refusal> {
    let template = value.get(key).and_then(Value::as_str).ok_or_else(|| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("testing criterion \"{criterion_name}\" needs a string \"{key}\""),
        )
    })?;
    compile_template(template).map_err(|error| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("testing criterion \"{criterion_name}\": {error}"),
        )
    })
}

async fn grade(
    app: &AppState,
    auth: &crate::state::AuthOutcome,
    criterion: &Criterion,
    sample_output: &str,
    item: &Value,
    usage: &mut BTreeMap<String, Usage>,
) -> Value {
    match criterion {
        Criterion::StringCheck(check) => {
            let rendered = render_template(&check.input, sample_output, item);
            criterion_result(
                &check.name,
                check.operation.compare(&rendered, &check.reference),
            )
        }
        Criterion::LabelModel(label) => {
            let rendered = render_template(&label.input, sample_output, item);
            let passed = label_model_passes(app, auth, label, &rendered, usage).await;
            criterion_result(&label.name, passed)
        }
    }
}

fn criterion_result(name: &str, passed: bool) -> Value {
    json!({
        "name": name,
        "passed": passed,
        "score": if passed { 1.0 } else { 0.0 },
    })
}

async fn label_model_passes(
    app: &AppState,
    auth: &crate::state::AuthOutcome,
    criterion: &LabelCriterion,
    input: &str,
    usage: &mut BTreeMap<String, Usage>,
) -> bool {
    usage.entry(criterion.model.clone()).or_default();
    let content = if criterion.prompt.is_empty() {
        input.to_owned()
    } else {
        format!("{}\n\n{}", criterion.prompt, input)
    };
    let body = json!({
        "model": criterion.model,
        "messages": [{"role": "user", "content": content}],
    });
    let response = dispatch_internal(
        app,
        Some(auth.clone()),
        Method::POST,
        "/v1/chat/completions",
        serde_json::to_vec(&body).unwrap_or_default(),
    )
    .await;
    let status = response.status();
    let bytes = match axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(
                model = %criterion.model,
                "the label model's response body could not be read: {error}"
            );
            return false;
        }
    };
    if !status.is_success() {
        tracing::warn!(
            model = %criterion.model,
            %status,
            message = %error_message(&bytes).unwrap_or_default(),
            "the label model refused the grading request; the criterion fails"
        );
        return false;
    }
    let response_value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                model = %criterion.model,
                "the label model answered with invalid JSON: {error}"
            );
            return false;
        }
    };
    record_usage(usage, &criterion.model, &response_value);
    let text = match assistant_text(&response_value) {
        Some(text) => text,
        None => {
            tracing::warn!(
                model = %criterion.model,
                "the label model answered without an assistant message"
            );
            return false;
        }
    };
    match match_label(&text, &criterion.labels) {
        Some(label) => criterion
            .passing
            .iter()
            .any(|passing| label.to_lowercase() == passing.as_str()),
        None => {
            tracing::warn!(
                model = %criterion.model,
                "the label model named no configured label; the criterion fails"
            );
            false
        }
    }
}

/// The longest label the text contains, case-insensitively.
///
/// Longest wins so a short label cannot shadow a longer one that starts with it: with labels
/// `pass` and `passing`, the answer "passing" is `passing`, not `pass`. `None` means the grader
/// named no configured label, which is a failed criterion rather than an error.
fn match_label<'a>(text: &str, labels: &'a [String]) -> Option<&'a str> {
    let lower = text.to_lowercase();
    let mut best: Option<&'a str> = None;
    for label in labels {
        let label_lower = label.to_lowercase();
        if label_lower.is_empty() || !lower.contains(&label_lower) {
            continue;
        }
        if best.is_none_or(|current| label.len() > current.len()) {
            best = Some(label);
        }
    }
    best
}

// -------------------------------------------------------------------------------------------
// Templates
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplatePart {
    Literal(String),
    SampleOutputText,
    ItemField(String),
}

/// Compile a criterion's `input` template.
///
/// Exactly two placeholders are understood: `{{sample.output_text}}` and `{{item.<field>}}`. A
/// placeholder this router does not understand is an error rather than an empty string: silently
/// rendering it empty would grade against the wrong text and report a pass or fail that has
/// nothing to do with the criterion the operator wrote.
fn compile_template(template: &str) -> Result<Vec<TemplatePart>, String> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        if open > 0 {
            parts.push(TemplatePart::Literal(rest[..open].to_owned()));
        }
        let after_open = &rest[open + 2..];
        let close = after_open.find("}}").ok_or_else(|| {
            format!("template placeholder starting at \"{after_open}\" has no closing \"}}\"")
        })?;
        let name = after_open[..close].trim();
        let part = match name {
            "sample.output_text" => TemplatePart::SampleOutputText,
            _ => match name.strip_prefix("item.") {
                Some(field)
                    if !field.is_empty()
                        && !field.contains(char::is_whitespace)
                        && !field.contains(['{', '}']) =>
                {
                    TemplatePart::ItemField(field.to_owned())
                }
                _ => {
                    return Err(format!(
                        "unknown template placeholder \"{name}\"; this router supports \
                         \"sample.output_text\" and \"item.<field>\""
                    ))
                }
            },
        };
        parts.push(part);
        rest = &after_open[close + 2..];
    }
    if !rest.is_empty() {
        parts.push(TemplatePart::Literal(rest.to_owned()));
    }
    Ok(parts)
}

fn render_template(parts: &[TemplatePart], sample_output: &str, item: &Value) -> String {
    let mut rendered = String::new();
    for part in parts {
        match part {
            TemplatePart::Literal(text) => rendered.push_str(text),
            TemplatePart::SampleOutputText => rendered.push_str(sample_output),
            TemplatePart::ItemField(field) => {
                rendered.push_str(&item_value_text(item.get(field)));
            }
        }
    }
    rendered
}

fn item_value_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

// -------------------------------------------------------------------------------------------
// Chat responses and usage
// -------------------------------------------------------------------------------------------

/// The assistant's text from a chat completion.
fn assistant_text(response: &Value) -> Option<String> {
    let content = response.pointer("/choices/0/message/content")?;
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut text = String::new();
            let mut saw_part = false;
            for part in parts {
                if let Some(piece) = part.get("text").and_then(Value::as_str) {
                    saw_part = true;
                    text.push_str(piece);
                }
            }
            saw_part.then_some(text)
        }
        _ => None,
    }
}

fn error_message(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_owned)
}

#[derive(Default, Clone, Copy)]
struct Usage {
    input: u64,
    output: u64,
    total: u64,
}

fn record_usage(usage: &mut BTreeMap<String, Usage>, model: &str, response: &Value) {
    let entry = usage.entry(model.to_owned()).or_default();
    let Some(reported) = response.get("usage") else {
        return;
    };
    let input = reported
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = reported
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = reported
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(input.saturating_add(output));
    entry.input = entry.input.saturating_add(input);
    entry.output = entry.output.saturating_add(output);
    entry.total = entry.total.saturating_add(total);
}

fn usage_json(usage: &BTreeMap<String, Usage>) -> Vec<Value> {
    usage
        .iter()
        .map(|(model, usage)| {
            json!({
                "model": model,
                "input_tokens": usage.input,
                "output_tokens": usage.output,
                "total_tokens": usage.total,
            })
        })
        .collect()
}

// -------------------------------------------------------------------------------------------
// Small shared helpers
// -------------------------------------------------------------------------------------------

fn parse_object(body: &[u8], what: &str) -> Result<Value, Refusal> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        Refusal::bad_request(
            "invalid_request_error",
            format!("the {what} body is not valid JSON: {error}"),
        )
    })?;
    if !value.is_object() {
        return Err(Refusal::bad_request(
            "invalid_request_error",
            format!("the {what} body must be a JSON object"),
        ));
    }
    Ok(value)
}

fn required_str<'a>(object: &'a Value, key: &str, what: &str) -> Result<&'a str, Refusal> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            Refusal::bad_request(
                "invalid_request_error",
                format!("{what} needs a non-empty string \"{key}\""),
            )
        })
}

/// Whether an id is safe to join to a path.
///
/// This is the security boundary described in the module docs. Ids this router generates are hex,
/// but a URL id is whatever the caller typed, so it is checked before it reaches a filesystem path.
/// Unlike [`crate::local_api::valid_id`], a `.` is *not* accepted: eval and run ids are minted
/// without one, and eval ids name a directory that run ids live under, so the stricter list keeps
/// `.` and `..` from ever naming a directory here. Existing stored ids all satisfy both checks.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn new_id(prefix: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut id = String::with_capacity(prefix.len() + bytes.len() * 2);
    id.push_str(prefix);
    for byte in bytes {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    id
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// -------------------------------------------------------------------------------------------
// Storage
// -------------------------------------------------------------------------------------------

fn storage_root() -> PathBuf {
    mr_core::config::state_dir().join("evals")
}

async fn write_json_async(path: PathBuf, value: Value) -> Result<(), String> {
    tokio::task::spawn_blocking(move || write_json_atomic(&path, &value))
        .await
        .map_err(|error| format!("the eval write task failed: {error}"))?
}

/// Write a JSON record atomically: a temporary file in the destination directory, then a rename.
///
/// The rename is what makes a stored eval or run whole. A reader either sees the previous record or
/// the new one, never a partially written file, and a crash leaves at most a `.tmp` file that the
/// next successful write does not depend on. This copy is deliberately not
/// [`crate::local_api::write_json_atomic`]: it fsyncs the temporary file before the rename, so a
/// completed run survives a power cut with its results, and it reports failures with this store's
/// own wording, which the run-retry logic matches on.
fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| format!("could not encode the eval record: {error}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| "the eval record has no parent directory".to_owned())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("could not create {}: {error}", parent.display()))?;

    let temp = parent.join(format!(".{}.tmp", new_id("write_")));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not write the eval record: {error}"));
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not publish the eval record: {error}"));
    }
    Ok(())
}

/// Read a stored eval record, off the async runtime's worker threads.
///
/// `Ok(None)` is "no such record", which a caller answers with a 404; every other failure is an
/// `Err`, which is a 500. This copy is deliberately not a shared one: it reports failures with this
/// store's own wording ("could not read the eval store: …"), which no other surface repeats.
async fn read_json_async(path: PathBuf) -> Result<Option<Value>, String> {
    let read = tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .map_err(|error| format!("the eval read task failed: {error}"))?;
    match read {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("a stored eval record is not valid JSON: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read the eval store: {error}")),
    }
}

// -------------------------------------------------------------------------------------------
// Tests
// -------------------------------------------------------------------------------------------
