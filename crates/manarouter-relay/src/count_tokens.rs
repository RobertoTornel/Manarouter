use axum::body::Body as AxumBody;
use axum::http::{header::CONTENT_TYPE, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;

use crate::quota::CHARS_PER_TOKEN;

pub const ESTIMATE_HEADER: &str = "x-manarouter-count-tokens-estimate";

pub const ESTIMATE_HEADER_VALUE: &str = "true";

pub fn estimate_input_tokens(body: &[u8]) -> u64 {
    bytes_to_tokens(body.len() as u64)
}

pub fn estimate_payload(body: &[u8]) -> String {
    serde_json::json!({ "input_tokens": estimate_input_tokens(body) }).to_string()
}

pub fn estimate_response(body: &[u8]) -> Response {
    let mut response = Response::new(AxumBody::from(estimate_payload(body)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static(ESTIMATE_HEADER),
        HeaderValue::from_static(ESTIMATE_HEADER_VALUE),
    );
    response
}

fn bytes_to_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(CHARS_PER_TOKEN).max(1)
}
