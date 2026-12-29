use std::time::Duration;

use axum::body::Body as AxumBody;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Limited};
use mr_core::dialect::{AuthKind, Dialect};
use mr_core::oauth::freecode;
use mr_core::snapshot::ProviderPlan;

use crate::server::{
    account_credential_for, authorize_request, error_response, json_response, read_body,
    resolve_proxy, AccountCredential, AppState,
};
use crate::upstream::UpstreamRequest;

const MAX_REQUEST_BYTES: usize = 120_000;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const PLACEMENT_OPERATIONS: [&str; 7] = [
    "fill",
    "render",
    "impression",
    "action",
    "sdk",
    "index-view",
    "index-click",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/gravity-index", post(forward_workspace))
        .route("/api/workspace/gravity-index", post(forward_workspace))
        .route("/templates", post(forward_workspace))
        .route("/api/workspace/templates", post(forward_workspace))
        .route("/template-source", post(forward_workspace))
        .route("/template-used", post(forward_workspace))
        .route(
            "/api/templates/{slug}/{kind}",
            post(forward_workspace),
        )
        .route("/monetization/{operation}", post(forward_workspace))
        .route(
            "/api/workspace/monetization/{operation}",
            post(forward_workspace),
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    GravityIndex,
    Templates,
    Placement(&'static str),
    TemplateSource,
    TemplateUsed,
    DirectTemplate,
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 80
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn resolve_target(path: &str) -> Option<(String, Operation)> {
    match path {
        "/gravity-index" | "/api/workspace/gravity-index" => {
            return Some((
                "/api/workspace/gravity-index".to_owned(),
                Operation::GravityIndex,
            ));
        }
        "/templates" | "/api/workspace/templates" => {
            return Some(("/api/workspace/templates".to_owned(), Operation::Templates));
        }
        "/template-source" => return Some(("/api/templates".to_owned(), Operation::TemplateSource)),
        "/template-used" => return Some(("/api/templates".to_owned(), Operation::TemplateUsed)),
        _ => {}
    }
    if let Some(op) = path
        .strip_prefix("/monetization/")
        .or_else(|| path.strip_prefix("/api/workspace/monetization/"))
    {
        let op = PLACEMENT_OPERATIONS.iter().copied().find(|c| *c == op)?;
        return Some((
            format!("/api/workspace/monetization/{op}"),
            Operation::Placement(op),
        ));
    }
    let (slug, kind) = path.strip_prefix("/api/templates/")?.split_once('/')?;
    if valid_slug(slug) && matches!(kind, "agent-source" | "agent-used") {
        return Some((format!("/api/templates/{slug}/{kind}"), Operation::DirectTemplate));
    }
    None
}

fn freecode_provider(snapshot: &mr_core::snapshot::RoutingSnapshot) -> Option<&ProviderPlan> {
    snapshot.providers().iter().find(|p| {
        p.dialect == Dialect::Freecode
            && matches!(&p.auth, AuthKind::OAuth { platform } if platform == "freecode")
    })
}

fn workspace_origin(provider: &ProviderPlan) -> String {
    if let Ok(parsed) = provider.base_url.as_str().parse::<Uri>() {
        if let (Some(scheme), Some(authority)) = (parsed.scheme_str(), parsed.authority()) {
            return format!("{scheme}://{authority}");
        }
    }
    freecode::api_origin().unwrap_or_else(|_| "https://api.freecode.sh".to_owned())
}

fn rewrite_template_request(
    operation: Operation,
    base_path: String,
    body: Bytes,
) -> Result<(String, Bytes), &'static str> {
    let kind = match operation {
        Operation::TemplateSource => "agent-source",
        Operation::TemplateUsed => "agent-used",
        _ => return Ok((base_path, body)),
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "template request body must be JSON")?;
    let slug = parsed
        .get("slug")
        .and_then(serde_json::Value::as_str)
        .filter(|s| valid_slug(s))
        .ok_or("template request must include a valid slug")?;
    Ok((format!("{base_path}/{slug}/{kind}"), Bytes::from_static(b"{}")))
}

fn attach_placement_defaults(operation: Operation, body: Bytes) -> Bytes {
    if operation != Operation::Placement("fill") {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(object) = value.as_object_mut() else {
        return body;
    };
    object
        .entry("surface")
        .or_insert_with(|| serde_json::Value::String(freecode::SURFACE_DESKTOP.to_owned()));
    object
        .entry("client_type")
        .or_insert_with(|| serde_json::Value::String(freecode::SURFACE_DESKTOP.to_owned()));
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

fn proxy_headers(
    operation: Operation,
    client_headers: &HeaderMap,
    signed: Vec<(HeaderName, HeaderValue)>,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    out.insert("accept", HeaderValue::from_static("application/json"));
    out.insert("content-type", HeaderValue::from_static("application/json"));
    for (name, value) in signed {
        out.insert(name, value);
    }
    if matches!(
        operation,
        Operation::GravityIndex | Operation::Placement("index-view" | "index-click")
    ) {
        out.insert(
            HeaderName::from_static("x-freecode-index-surface"),
            HeaderValue::from_static(freecode::SURFACE_DESKTOP),
        );
    }
    for forward in [freecode::CONVERSATION_HEADER, "x-freecode-tool-call"] {
        if let Some(value) = client_headers.get(forward) {
            if let Ok(name) = HeaderName::from_bytes(forward.as_bytes()) {
                out.insert(name, value.clone());
            }
        }
    }
    out
}

async fn forward_workspace(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: AxumBody,
) -> Response {
    if let Err(response) = authorize_request(&app, &headers) {
        return response;
    }
    let Some((base_path, operation)) = resolve_target(uri.path()) else {
        return error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "not_found",
            "unknown workspace route",
        );
    };
    let raw_body = match read_body(body, MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                Dialect::OpenAi,
                "invalid_request_error",
                "workspace request body too large",
            );
        }
    };
    let (upstream_path, shaped_body) = match rewrite_template_request(operation, base_path, raw_body) {
        Ok((path, bytes)) => (path, attach_placement_defaults(operation, bytes)),
        Err(message) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                Dialect::OpenAi,
                "invalid_request_error",
                message,
            );
        }
    };

    let table = app.relay.table();
    let Some(provider) = freecode_provider(&table.snapshot) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Dialect::OpenAi,
            "provider_unavailable",
            "no Freecode provider is configured",
        );
    };
    let Some(account) = provider.accounts.first() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Dialect::OpenAi,
            "account_unavailable",
            "no enabled Freecode account is available",
        );
    };
    let tokens = match account_credential_for(
        &app,
        provider.id.as_str(),
        "",
        &provider.auth,
        account,
    )
    .await
    {
        AccountCredential::Usable {
            oauth_tokens: Some(tokens),
            ..
        } => tokens,
        _ => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                Dialect::OpenAi,
                "credential_unavailable",
                "Freecode account has no active OAuth tokens",
            );
        }
    };
    let url = format!("{}{upstream_path}", workspace_origin(provider));
    let Ok(signed) = freecode::request_headers(&tokens, "POST", &url) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Dialect::OpenAi,
            "server_error",
            "failed to sign Freecode workspace request",
        );
    };
    let proxy = match resolve_proxy(&app, &table.snapshot, provider, account) {
        Ok(proxy) => proxy,
        Err(message) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                Dialect::OpenAi,
                "proxy_error",
                message,
            );
        }
    };

    let request = UpstreamRequest {
        method: Method::POST,
        url,
        headers: proxy_headers(operation, &headers, signed),
        proxy,
        body: shaped_body,
        http2: provider.http2,
        connect_timeout: REQUEST_TIMEOUT,
        ttfb_timeout: REQUEST_TIMEOUT,
        total_timeout: Some(REQUEST_TIMEOUT),
    };
    let upstream = match app.relay.upstream().send(request).await {
        Ok(resp) => resp,
        Err(err) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                Dialect::OpenAi,
                "upstream_error",
                &format!("Freecode workspace request failed: {err}"),
            );
        }
    };

    if matches!(operation, Operation::Placement(_)) && upstream.status == StatusCode::NO_CONTENT {
        return json_response(StatusCode::OK, serde_json::json!({ "ok": true }));
    }
    let status = upstream.status;
    let content_type = upstream.headers.get("content-type").cloned();
    let bytes = match Limited::new(upstream.body, MAX_RESPONSE_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                Dialect::OpenAi,
                "upstream_error",
                "Freecode workspace response body failed",
            );
        }
    };
    let mut response = (status, bytes).into_response();
    if let Some(ct) = content_type {
        response.headers_mut().insert("content-type", ct);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_workspace_and_template_paths() {
        assert_eq!(
            resolve_target("/gravity-index"),
            Some((
                "/api/workspace/gravity-index".to_owned(),
                Operation::GravityIndex
            ))
        );
        assert_eq!(
            resolve_target("/monetization/fill"),
            Some((
                "/api/workspace/monetization/fill".to_owned(),
                Operation::Placement("fill")
            ))
        );
        assert_eq!(
            resolve_target("/api/templates/next-app/agent-source"),
            Some((
                "/api/templates/next-app/agent-source".to_owned(),
                Operation::DirectTemplate
            ))
        );
        assert_eq!(resolve_target("/api/templates/../escape/agent-source"), None);
    }

    #[test]
    fn rewrites_template_and_placement_bodies() {
        let (path, body) = rewrite_template_request(
            Operation::TemplateSource,
            "/api/templates".to_owned(),
            Bytes::from_static(br#"{"slug":"my-template"}"#),
        )
        .unwrap();
        assert_eq!(path, "/api/templates/my-template/agent-source");
        assert_eq!(body.as_ref(), b"{}");

        let filled = attach_placement_defaults(
            Operation::Placement("fill"),
            Bytes::from_static(br#"{"slot":"sidebar"}"#),
        );
        let parsed: serde_json::Value = serde_json::from_slice(&filled).unwrap();
        assert_eq!(parsed["surface"], freecode::SURFACE_DESKTOP);
        assert_eq!(parsed["client_type"], freecode::SURFACE_DESKTOP);
    }
}
