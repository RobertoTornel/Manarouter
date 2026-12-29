use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as RoutePath, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use rand::RngCore;
use serde_json::{json, Value};

use crate::local_api::{now_seconds, Refusal};
use crate::server::{authorize_request, dispatch_internal, json_response, AppState};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/evals", post(create_eval))
        .route("/v1/evals/{id}", get(retrieve_eval))
        .route("/v1/evals/{id}/runs", post(create_run))
        .route("/v1/evals/{id}/runs/{run_id}", get(retrieve_run))
}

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

async fn create_run_inner(
    app: &AppState,
    auth: &crate::state::AuthOutcome,
    eval_id: &str,
    body: &[u8],
) -> Result<Value, Refusal> {
    let eval = load_eval(eval_id).await?;
    let request = parse_object(body, "eval run")?;
    validate_run_envelope(&request)?;

    let criteria = parse_criteria(&eval)?;
    let items = load_run_items(app, &request).await?;

    let mut models = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        models.push(resolve_model(item, &eval, index)?);
    }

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
            Err((status, code, message)) => {
                return Err(Refusal::with_status(status, code, message))
            }
        };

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

async fn read_batch_file(app: &AppState, file_id: &str) -> Result<Vec<u8>, Refusal> {
    app.batch
        .file_bytes(file_id)
        .await
        .ok_or_else(|| Refusal::not_found("file", file_id))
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplatePart {
    Literal(String),
    SampleOutputText,
    ItemField(String),
}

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

fn storage_root() -> PathBuf {
    mr_core::config::state_dir().join("evals")
}

async fn write_json_async(path: PathBuf, value: Value) -> Result<(), String> {
    tokio::task::spawn_blocking(move || write_json_atomic(&path, &value))
        .await
        .map_err(|error| format!("the eval write task failed: {error}"))?
}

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
