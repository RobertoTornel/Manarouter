use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use serde_json::{json, Value};

use crate::api::{relay_control_url, sync_client, ApiError, ApiResult, JsonBody};
use crate::state::AppState;

const MAX_TEST_RESPONSE_BYTES: usize = 1 << 20;
const MODEL_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn timeout_message(timeout: std::time::Duration) -> String {
    format!(
        "the model test got no answer within {} s; a reasoning model can be this slow, so retry, \
         or check the relay log for the provider's own error",
        timeout.as_secs()
    )
}

fn transport_message(url: &str, refused: bool, error: &str) -> String {
    if refused {
        format!("the relay is not answering on {url}; start it and try again")
    } else {
        format!("the model test could not reach the relay: {error}")
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/pricing/sync", post(sync_pricing))
        .route(
            "/api/providers/{id}/pricing/sync",
            post(sync_provider_pricing),
        )
        .route("/api/models/test", post(test_model))
}

#[derive(Debug, serde::Deserialize)]
struct ModelTestRequest {
    provider: String,
    model: String,
    #[serde(default = "default_test_prompt")]
    prompt: String,
}

fn default_test_prompt() -> String {
    "Reply with exactly: OK".into()
}

async fn test_model(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let request: ModelTestRequest = serde_json::from_value(body).map_err(|e| {
        ApiError::bad(
            "invalid_body",
            format!("the request could not be read: {e}"),
        )
    })?;
    let config = state.current_config().await;
    let provider = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == request.provider)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {}", request.provider)))?;
    provider
        .accounts
        .iter()
        .find(|a| a.enabled)
        .ok_or_else(|| ApiError::bad("no_account", "the provider has no enabled account"))?;
    provider
        .models
        .iter()
        .find(|m| m.id == request.model)
        .ok_or_else(|| {
            ApiError::bad(
                "unknown_model",
                "the model is not configured for this provider",
            )
        })?;
    let relay = relay_control_url(&state, "/control/probe");
    let control_token = mr_core::control_auth::load_token().map_err(|e| {
        ApiError::bad_gateway(format!("the relay control token is unavailable: {e}"))
    })?;
    let payload = serde_json::to_vec(&json!({
        "model": format!("{}/{}", request.provider, request.model),
        "prompt": request.prompt,
    }))
    .map_err(|e| ApiError::internal(format!("the test request could not be encoded: {e}")))?;
    let (status, response_body) = send_json(
        &relay,
        &[
            ("content-type", "application/json"),
            (mr_core::control_auth::HEADER, control_token.as_str()),
        ],
        &payload,
        MODEL_TEST_TIMEOUT,
    )
    .await?;
    let parsed: Value = serde_json::from_slice(&response_body)
        .map_err(|_| ApiError::bad_gateway("the model test returned invalid JSON"))?;
    if !status.is_success() {
        let message = refusal_message(&parsed).unwrap_or("the relay refused the test");
        return Err(probe_failure(status, message));
    }
    let answer = tested_answer(&parsed)?;
    Ok(Json(
        json!({"provider": request.provider, "model": request.model, "ok": true, "response": answer}),
    ))
}

fn refusal_message(parsed: &Value) -> Option<&str> {
    let error = parsed.get("error").unwrap_or(parsed);
    [
        error.get("message"),
        error.get("detail"),
        parsed.get("detail"),
        parsed.get("message"),
        Some(error),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .next()
}

fn tested_answer(parsed: &Value) -> ApiResult<Value> {
    if parsed.get("probe") == Some(&Value::String("audio-speech".into())) {
        if let Some(count) = parsed.get("voices").and_then(Value::as_u64) {
            return Ok(Value::String(format!(
                "speech route serves: {count} voices on the roster"
            )));
        }
        let bytes = parsed.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let media = parsed
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or("audio");
        return Ok(Value::String(format!(
            "audio served: {bytes} bytes of {media}"
        )));
    }
    if parsed.get("object") == Some(&Value::String("list".into())) {
        let dims = parsed
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("embedding"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if dims > 0 {
            return Ok(Value::String(format!(
                "embedding served: {dims} dimensions"
            )));
        }
    }
    if parsed.get("choices").is_none() && parsed.get("output").is_some() {
        if let Some(text) = parsed
            .get("output_text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            return Ok(Value::String(text.to_owned()));
        }
        let texts: Vec<&str> = parsed
            .get("output")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("content"))
                    .filter_map(Value::as_array)
                    .flat_map(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part.get("text"))
                            .filter_map(Value::as_str)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let text = texts.join("");
        if text.trim().is_empty() {
            let status = parsed
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(ApiError::bad_gateway(format!(
                "the model answered with no text (status: {status})"
            )));
        }
        return Ok(Value::String(text));
    }
    let choice = parsed.get("choices").and_then(|c| c.get(0));
    let message = choice.and_then(|c| c.get("message"));
    let called_a_tool = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    let content = message
        .map(|m| &m["content"])
        .cloned()
        .unwrap_or(Value::Null);
    if !called_a_tool && !has_text(&content) {
        let reason = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(ApiError::bad_gateway(format!(
            "the model answered with no text (finish reason: {reason})"
        )));
    }
    Ok(content)
}

fn has_text(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(parts) => parts.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        }),
        _ => false,
    }
}

fn probe_failure(upstream: StatusCode, message: &str) -> ApiError {
    let status = if upstream == StatusCode::UNAUTHORIZED {
        StatusCode::BAD_GATEWAY
    } else {
        upstream
    };
    ApiError::upstream(status, format!("the relay answered {upstream}: {message}"))
}

async fn send_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: std::time::Duration,
) -> ApiResult<(StatusCode, Bytes)> {
    let mut builder = Request::builder()
        .method(if body.is_empty() {
            http::Method::GET
        } else {
            http::Method::POST
        })
        .uri(url);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(Full::new(Bytes::copy_from_slice(body)))
        .map_err(|e| ApiError::internal(format!("could not build model request: {e}")))?;
    let response = tokio::time::timeout(timeout, sync_client().request(request))
        .await
        .map_err(|_| ApiError::bad_gateway(timeout_message(timeout)))?
        .map_err(|e| {
            ApiError::bad_gateway(transport_message(url, e.is_connect(), &e.to_string()))
        })?;
    let status = response.status();
    let body = tokio::time::timeout(
        timeout,
        Limited::new(response.into_body(), MAX_TEST_RESPONSE_BYTES).collect(),
    )
    .await
    .map_err(|_| ApiError::bad_gateway(timeout_message(timeout)))?
    .map_err(|e| ApiError::bad_gateway(format!("could not read model-test response: {e}")))?
    .to_bytes();
    Ok((status, body))
}

async fn sync_pricing(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    refresh_reference_prices(state, None).await
}

async fn sync_provider_pricing(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    refresh_reference_prices(state, Some(&id)).await
}

async fn refresh_reference_prices(state: AppState, id: Option<&str>) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    if id.is_some_and(|id| {
        !config
            .providers
            .iter()
            .any(|provider| provider.id.as_str() == id)
    }) {
        return Err(ApiError::not_found("no such provider"));
    }
    let mut updated = 0;
    for provider in config
        .providers
        .iter_mut()
        .filter(|p| id.is_none_or(|id| p.id.as_str() == id))
    {
        for model in &mut provider.models {
            updated += usize::from(mr_core::pricing::apply_reference_price(
                provider.id.as_str(),
                model,
            ));
        }
    }
    if updated != 0 {
        state.commit_locked(config).await?;
    }
    Ok(Json(json!({
        "updated": updated,
        "manual_overrides_preserved": true,
        "message": format!("Updated reference prices for {updated} models.")
    })))
}
