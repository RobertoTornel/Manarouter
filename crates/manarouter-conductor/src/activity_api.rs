use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use serde_json::Value;

use crate::api::{relay_control_url, sync_client, ApiError, ApiResult};
use crate::state::AppState;

const MAX_ACTIVITY_BYTES: usize = 256 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/activity", get(activity))
}

async fn activity(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let port = state.running_relay_port();
    let url = relay_control_url(&state, "/control/activity");
    let control_token = mr_core::control_auth::load_token().map_err(|e| {
        ApiError::upstream(
            StatusCode::BAD_GATEWAY,
            format!("the relay control token is unavailable: {e}"),
        )
    })?;
    let request = Request::builder()
        .method(http::Method::GET)
        .uri(&url)
        .header(http::header::ACCEPT, "application/json")
        .header(mr_core::control_auth::HEADER, control_token.as_str())
        .body(Full::new(Bytes::new()))
        .map_err(|e| ApiError::internal(format!("could not build the activity request: {e}")))?;

    let response = tokio::time::timeout(Duration::from_secs(5), sync_client().request(request))
        .await
        .map_err(|_| relay_unreachable(port, "it did not answer within 5s"))?
        .map_err(|e| relay_unreachable(port, &format!("the connection failed: {e}")))?;

    let status = response.status();
    let body = tokio::time::timeout(
        Duration::from_secs(5),
        Limited::new(response.into_body(), MAX_ACTIVITY_BYTES).collect(),
    )
    .await
    .map_err(|_| relay_unreachable(port, "it did not finish answering within 5s"))?
    .map_err(|e| relay_unreachable(port, &format!("its answer could not be read: {e}")))?
    .to_bytes();

    if !status.is_success() {
        return Err(ApiError::upstream(
            StatusCode::BAD_GATEWAY,
            format!(
                "the relay answered {status} for its activity endpoint: {}",
                snippet(&body)
            ),
        ));
    }

    let payload: Value = serde_json::from_slice(&body).map_err(|_| {
        ApiError::upstream(
            StatusCode::BAD_GATEWAY,
            "the relay's activity answer is not JSON; it is not the endpoint this panel expects",
        )
    })?;
    Ok(Json(payload))
}

fn relay_unreachable(port: u16, detail: &str) -> ApiError {
    ApiError::upstream(
        StatusCode::BAD_GATEWAY,
        format!(
            "the relay is not answering on 127.0.0.1:{port} ({detail}); combo activity is unknown \
             until it is running"
        ),
    )
}

fn snippet(body: &[u8]) -> String {
    const LIMIT: usize = 200;
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let head: String = text.chars().take(LIMIT).collect();
    format!("{head}…")
}
