//! Freecode's workspace surfaces that are not model inference: monetization placements, the
//! gravity index, and template source/usage markers.
//!
//! The Freecode terminal proxies these paths from its loopback server to the Freecode API origin
//! (`api.freecode.sh`) with an authenticated DPoP proof. The relay offers the same forwarding for a
//! Freecode provider, so a client pointed at the relay can use those surfaces without its own
//! credential.
//!
//! ## Routes
//!
//! - `POST /gravity-index` and `POST /api/workspace/gravity-index`
//! - `POST /templates` and `POST /api/workspace/templates`
//! - `POST /template-source`, `POST /template-used`, and `POST /api/templates/{slug}/agent-source|agent-used`
//! - `POST /monetization/{operation}` and `POST /api/workspace/monetization/{operation}` for the
//!   seven placement operations the client allows.
//!
//! Only `POST` is accepted, matching the client's own loopback proxy, which answers other methods
//! with an empty 405.
//!
//! ## Request shaping
//!
//! The client's proxy parses the body as JSON (invalid JSON is a 400
//! `invalid_messages_request`), caps it at 120000 bytes, and adds correlation headers:
//!
//! - `user-agent` is forwarded when present.
//! - `/gravity-index` receives `x-freecode-conversation` and `x-freecode-tool-call` (both default
//!   to the empty string when absent).
//! - `/gravity-index`, `/monetization/index-view` and `/monetization/index-click` receive
//!   `x-freecode-index-surface`, defaulting to `tui-v2`.
//! - `/template-source` and `/template-used` require `{"slug":"<slug>"}` (`^[a-z0-9]+(?:-[a-z0-9]+)*$`,
//!   at most 80 characters; otherwise an empty 400) and become `{}` posted to
//!   `/api/templates/<slug>/agent-source|agent-used`.
//! - A `monetization/fill` body is merged with the desktop placement fields
//!   `surface:"desktop"`, `clientFamily:"desktop"`, `placementIds:["desktop-working"]`, as the
//!   client's placement helper does.
//!
//! A `204` from the upstream placement endpoint becomes `200 {}`; the client's placement helper
//! treats an empty 204 that way so callers can always read JSON. Other answers keep their status
//! and body, with `cache-control: no-store`.
//!
//! ## Credential
//!
//! The route uses the first provider in the routing table whose auth is OAuth on the `freecode`
//! platform, and returns an error when no such provider or usable account exists. The upstream URL
//! is built from the Freecode API origin rather than the provider's `/api/workspace/inference/v1`
//! base, because these routes live directly under `/api/workspace` and `/api/templates`.

use axum::body::Body as AxumBody;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use mr_core::dialect::{AuthKind, Dialect};
use mr_core::snapshot::ProviderPlan;

use crate::server::{
    account_credential_for, authorize_request, error_response, json_response, read_body,
    resolve_proxy, AccountCredential, AppState,
};
use crate::upstream::UpstreamRequest;

/// The client proxy's limit for these JSON metadata routes.
const MAX_REQUEST_BYTES: usize = 120_000;
/// A metadata response is small; cap what the relay will read from upstream.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

const DEFAULT_INDEX_SURFACE: &str = "tui-v2";
const PLACEMENT_OPERATIONS: [&str; 7] = [
    "fill",
    "render",
    "impression",
    "action",
    "sdk",
    "index-view",
    "index-click",
];

/// The workspace routes, ready to be merged into the relay's router.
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
            post(forward_workspace_template),
        )
        .route("/monetization/{operation}", post(forward_workspace))
        .route(
            "/api/workspace/monetization/{operation}",
            post(forward_workspace),
        )
}

/// The upstream path a client path maps to, plus how the body and headers must be shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceTarget {
    path: String,
    operation: Operation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    GravityIndex,
    Templates,
    Placement(&'static str),
    TemplateSource,
    TemplateUsed,
    DirectTemplate(&'static str),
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

fn placement_operation(op: &str) -> Option<&'static str> {
    PLACEMENT_OPERATIONS
        .iter()
        .copied()
        .find(|candidate| *candidate == op)
}

/// Map a client request path to the Freecode API path the client's proxy would send.
fn workspace_target(path: &str) -> Option<WorkspaceTarget> {
    let exact = match path {
        "/gravity-index" | "/api/workspace/gravity-index" => Some((
            "/api/workspace/gravity-index".to_owned(),
            Operation::GravityIndex,
        )),
        "/templates" | "/api/workspace/templates" => {
            Some(("/api/workspace/templates".to_owned(), Operation::Templates))
        }
        "/template-source" => Some(("/api/templates".to_owned(), Operation::TemplateSource)),
        "/template-used" => Some(("/api/templates".to_owned(), Operation::TemplateUsed)),
        _ => None,
    };
    if let Some((path, operation)) = exact {
        return Some(WorkspaceTarget { path, operation });
    }
    if let Some(op) = path
        .strip_prefix("/monetization/")
        .or_else(|| path.strip_prefix("/api/workspace/monetization/"))
    {
        let op = placement_operation(op)?;
        return Some(WorkspaceTarget {
            path: format!("/api/workspace/monetization/{op}"),
            operation: Operation::Placement(op),
        });
    }
    let rest = path.strip_prefix("/api/templates/")?;
    let (slug, kind) = rest.split_once('/')?;
    if !valid_slug(slug) {
        return None;
    }
    let kind: &'static str = match kind {
        "agent-source" => "agent-source",
        "agent-used" => "agent-used",
        _ => return None,
    };
    Some(WorkspaceTarget {
        path: format!("/api/templates/{slug}/{kind}"),
        operation: Operation::DirectTemplate(kind),
    })
}

enum BodyShapingError {
    InvalidJson,
    InvalidTemplate,
    InvalidFill,
}

impl IntoResponse for BodyShapingError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidJson => error_response(
                StatusCode::BAD_REQUEST,
                Dialect::OpenAi,
                "invalid_messages_request",
                "the request body is not valid JSON",
            ),
            Self::InvalidTemplate => {
                (StatusCode::BAD_REQUEST, [("cache-control", "no-store")], "").into_response()
            }
            Self::InvalidFill => error_response(
                StatusCode::BAD_REQUEST,
                Dialect::OpenAi,
                "invalid_request_error",
                "a monetization fill body must be a JSON object",
            ),
        }
    }
}

/// Apply the client proxy's body rules and return `(upstream_path, body_json_bytes)`.
fn shape_body(target: &WorkspaceTarget, raw: &[u8]) -> Result<(String, Bytes), BodyShapingError> {
    let value: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| BodyShapingError::InvalidJson)?;

    match target.operation {
        Operation::TemplateSource | Operation::TemplateUsed => {
            let kind = if target.operation == Operation::TemplateSource {
                "agent-source"
            } else {
                "agent-used"
            };
            let slug = value
                .get("slug")
                .and_then(serde_json::Value::as_str)
                .filter(|slug| valid_slug(slug))
                .ok_or(BodyShapingError::InvalidTemplate)?;
            Ok((
                format!("/api/templates/{slug}/{kind}"),
                Bytes::from_static(b"{}"),
            ))
        }
        Operation::Placement("fill") => {
            let serde_json::Value::Object(mut map) = value else {
                return Err(BodyShapingError::InvalidFill);
            };
            map.insert(
                "surface".to_owned(),
                serde_json::Value::String("desktop".to_owned()),
            );
            map.insert(
                "clientFamily".to_owned(),
                serde_json::Value::String("desktop".to_owned()),
            );
            map.insert(
                "placementIds".to_owned(),
                serde_json::json!(["desktop-working"]),
            );
            let bytes = serde_json::to_vec(&serde_json::Value::Object(map))
                .map_err(|_| BodyShapingError::InvalidJson)?;
            Ok((target.path.clone(), Bytes::from(bytes)))
        }
        _ => {
            let bytes = serde_json::to_vec(&value).map_err(|_| BodyShapingError::InvalidJson)?;
            Ok((target.path.clone(), Bytes::from(bytes)))
        }
    }
}

/// The headers the client's proxy adds to a workspace request, given the incoming request.
fn proxy_headers(
    client_headers: &HeaderMap,
    operation: &Operation,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    if let Some(user_agent) = client_headers.get("user-agent") {
        out.push((HeaderName::from_static("user-agent"), user_agent.clone()));
    }
    let is_gravity = matches!(operation, Operation::GravityIndex);
    if is_gravity {
        for name in ["x-freecode-conversation", "x-freecode-tool-call"] {
            let value = client_headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if let Ok(value) = HeaderValue::from_str(value) {
                out.push((HeaderName::from_static(name), value));
            }
        }
    }
    let index_surface = matches!(
        operation,
        Operation::GravityIndex
            | Operation::Placement("index-view")
            | Operation::Placement("index-click")
    );
    if index_surface {
        let value = match client_headers
            .get("x-freecode-index-surface")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(value) => value,
            None => DEFAULT_INDEX_SURFACE,
        };
        if let Ok(value) = HeaderValue::from_str(value) {
            out.push((HeaderName::from_static("x-freecode-index-surface"), value));
        }
    }
    out
}

fn build_headers(
    provider: &ProviderPlan,
    tokens: &mr_core::oauth::TokenSet,
    url: &str,
    client_headers: &HeaderMap,
    operation: &Operation,
) -> Result<HeaderMap, &'static str> {
    let mut map = HeaderMap::new();
    for (name, value) in &provider.headers {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            continue;
        };
        map.insert(name, value);
    }
    let signed = mr_core::oauth::freecode::request_headers(tokens, "POST", url)
        .map_err(|_| "the Freecode account is missing a valid proof-of-possession credential")?;
    for (name, value) in signed {
        map.insert(name, value);
    }
    map.insert("content-type", HeaderValue::from_static("application/json"));
    for (name, value) in proxy_headers(client_headers, operation) {
        map.insert(name, value);
    }
    Ok(map)
}

async fn forward_workspace(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: AxumBody,
) -> Response {
    forward_inner(app, headers, uri.path(), body).await
}

async fn forward_workspace_template(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: AxumBody,
) -> Response {
    forward_inner(app, headers, uri.path(), body).await
}

async fn forward_inner(app: AppState, headers: HeaderMap, path: &str, body: AxumBody) -> Response {
    if let Err(denied) = authorize_request(&app, &headers) {
        return denied;
    }
    let Some(target) = workspace_target(path) else {
        return error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "unsupported_endpoint",
            &format!("no workspace route matches {path}"),
        );
    };
    let raw = match read_body(body, MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(crate::server::BodyError::TooLarge) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                Dialect::OpenAi,
                "payload_too_large",
                &format!("the request body exceeds {MAX_REQUEST_BYTES} bytes"),
            )
        }
        Err(error) => return error.into_response(),
    };
    let (upstream_path, shaped_body) = match shape_body(&target, &raw) {
        Ok(shaped) => shaped,
        Err(error) => return error.into_response(),
    };
    let api_origin = match mr_core::oauth::freecode::api_origin() {
        Ok(origin) => origin,
        Err(_) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                Dialect::OpenAi,
                "server_error",
                "the Freecode API origin is not configured correctly",
            )
        }
    };
    let url = format!("{api_origin}{upstream_path}");

    let table = app.relay.table();
    let health = app.health.view();
    let now_ms = mr_core::ids::now_millis().max(0) as u64;
    let load = app.account_inflight.snapshot();
    let mut last_refusal: Option<Response> = None;

    for provider in table.snapshot.providers() {
        if !matches!(&provider.auth, AuthKind::OAuth { platform } if platform == "freecode") {
            continue;
        }
        let mut candidates: Vec<_> = provider
            .accounts
            .iter()
            .filter(|account| {
                crate::select::account_available(account.id.as_str(), &health, now_ms)
            })
            .collect();
        candidates.sort_by_key(|account| load.get(account.id.as_str()).copied().unwrap_or(0));
        for account in candidates {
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
                AccountCredential::Usable {
                    oauth_tokens: None, ..
                } => {
                    last_refusal = Some(error_response(
                        StatusCode::UNAUTHORIZED,
                        Dialect::OpenAi,
                        "invalid_session",
                        "the Freecode account has no OAuth session",
                    ));
                    continue;
                }
                AccountCredential::Unusable(_) => {
                    last_refusal = Some(error_response(
                        StatusCode::UNAUTHORIZED,
                        Dialect::OpenAi,
                        "authentication_required",
                        "no Freecode account has a usable credential; sign in with `mr account add freecode`",
                    ));
                    continue;
                }
                AccountCredential::VaultUnreadable(error) => {
                    tracing::error!(%error, "the credential vault could not be read");
                    return error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        Dialect::OpenAi,
                        "server_error",
                        "the credential vault could not be read",
                    );
                }
            };
            let upstream_headers =
                match build_headers(provider, &tokens, &url, &headers, &target.operation) {
                    Ok(headers) => headers,
                    Err(message) => {
                        return error_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            Dialect::OpenAi,
                            "server_error",
                            message,
                        )
                    }
                };
            let proxy = match resolve_proxy(&app, &table.snapshot, provider, account) {
                Ok(proxy) => proxy,
                Err(message) => {
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "proxy_error",
                        message,
                    )
                }
            };
            let proxy_endpoint = proxy.as_ref().map(|choice| choice.endpoint.clone());
            let request = UpstreamRequest {
                method: axum::http::Method::POST,
                url: url.clone(),
                headers: upstream_headers,
                proxy: proxy_endpoint,
                body: shaped_body.clone(),
                http2: provider.http2,
                connect_timeout: std::time::Duration::from_millis(provider.connect_timeout_ms),
                ttfb_timeout: std::time::Duration::from_millis(provider.ttfb_timeout_ms),
                total_timeout: (provider.total_timeout_ms > 0)
                    .then(|| std::time::Duration::from_millis(provider.total_timeout_ms)),
            };
            let response = match app.relay.upstream().send(request).await {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!(provider = %provider.id, %error, "workspace request failed");
                    last_refusal = Some(error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "upstream_error",
                        &format!("the workspace request failed: {error}"),
                    ));
                    continue;
                }
            };
            let status = response.status;
            let response = match app
                .relay
                .upstream()
                .read_all(response.body, MAX_RESPONSE_BYTES)
                .await
            {
                Ok(body) => (status, response.headers, body),
                Err(error) => {
                    last_refusal = Some(error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "upstream_error",
                        &format!("the workspace response could not be read: {error}"),
                    ));
                    continue;
                }
            };
            if status.is_success() {
                app.health
                    .record_success(provider.id.as_str(), account.id.as_str(), "");
            }
            return workspace_response(&target.operation, response);
        }
    }
    last_refusal.unwrap_or_else(|| {
        error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "no_freecode_provider",
            "no Freecode provider is configured",
        )
    })
}

fn workspace_response(
    operation: &Operation,
    (status, upstream_headers, body): (StatusCode, HeaderMap, Bytes),
) -> Response {
    if status == StatusCode::NO_CONTENT && matches!(operation, Operation::Placement(_)) {
        return json_response(StatusCode::OK, serde_json::json!({}));
    }
    let content_type = upstream_headers
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let mut response = Response::new(AxumBody::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert("content-type", content_type);
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_client_proxy_paths() {
        assert_eq!(
            workspace_target("/gravity-index"),
            Some(WorkspaceTarget {
                path: "/api/workspace/gravity-index".into(),
                operation: Operation::GravityIndex
            })
        );
        assert_eq!(
            workspace_target("/templates"),
            Some(WorkspaceTarget {
                path: "/api/workspace/templates".into(),
                operation: Operation::Templates
            })
        );
        for op in PLACEMENT_OPERATIONS {
            let path = format!("/monetization/{op}");
            assert_eq!(
                workspace_target(&path),
                Some(WorkspaceTarget {
                    path: format!("/api/workspace/monetization/{op}"),
                    operation: Operation::Placement(op),
                })
            );
        }
        assert_eq!(workspace_target("/monetization/unknown"), None);
        assert_eq!(workspace_target("/v1/messages"), None);
        assert_eq!(
            workspace_target("/api/templates/hello-world/agent-source"),
            Some(WorkspaceTarget {
                path: "/api/templates/hello-world/agent-source".into(),
                operation: Operation::DirectTemplate("agent-source"),
            })
        );
        assert_eq!(workspace_target("/api/templates/Bad/agent-source"), None);
        assert_eq!(
            workspace_target("/api/workspace/gravity-index"),
            Some(WorkspaceTarget {
                path: "/api/workspace/gravity-index".into(),
                operation: Operation::GravityIndex
            })
        );
    }

    #[test]
    fn template_source_and_used_rewrite_to_api_templates_and_empty_body() {
        let source = workspace_target("/template-source").unwrap();
        let (path, body) = match shape_body(&source, br#"{"slug":"my-template"}"#) {
            Ok(shaped) => shaped,
            Err(_) => panic!("valid template body was refused"),
        };
        assert_eq!(path, "/api/templates/my-template/agent-source");
        assert_eq!(&body[..], b"{}");

        let used = workspace_target("/template-used").unwrap();
        let (path, _) = match shape_body(&used, br#"{"slug":"a-b-c"}"#) {
            Ok(shaped) => shaped,
            Err(_) => panic!("valid template body was refused"),
        };
        assert_eq!(path, "/api/templates/a-b-c/agent-used");
        for bad in [
            &br#"{"slug":"Bad"}"#[..],
            br#"{"slug":"-bad"}"#,
            br#"{"slug":"a--b"}"#,
            br#"{"slug":""}"#,
            br#"{"slug":123}"#,
            br#"[]"#,
        ] {
            assert!(
                matches!(
                    shape_body(&used, bad),
                    Err(BodyShapingError::InvalidTemplate)
                ),
                "{bad:?}"
            );
        }
        assert!(matches!(
            shape_body(&used, b"not json"),
            Err(BodyShapingError::InvalidJson)
        ));
    }

    #[test]
    fn fill_body_gets_desktop_placement_fields() {
        let fill = workspace_target("/monetization/fill").unwrap();
        let (path, body) = match shape_body(&fill, br#"{"conversationId":"c1","surface":"tui"}"#) {
            Ok(shaped) => shaped,
            Err(_) => panic!("fill body refused"),
        };
        assert_eq!(path, "/api/workspace/monetization/fill");
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["conversationId"], "c1");
        assert_eq!(value["surface"], "desktop");
        assert_eq!(value["clientFamily"], "desktop");
        assert_eq!(
            value["placementIds"],
            serde_json::json!(["desktop-working"])
        );
    }

    #[test]
    fn proxy_headers_forward_correlation_and_default_surface() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("FreeCode/0.1.0"));
        headers.insert(
            "x-freecode-conversation",
            HeaderValue::from_static("conv-1"),
        );
        headers.insert("x-freecode-tool-call", HeaderValue::from_static("call-1"));
        let map: HeaderMap = proxy_headers(&headers, &Operation::GravityIndex)
            .into_iter()
            .collect();
        assert_eq!(map.get("user-agent").unwrap(), "FreeCode/0.1.0");
        assert_eq!(map.get("x-freecode-conversation").unwrap(), "conv-1");
        assert_eq!(map.get("x-freecode-tool-call").unwrap(), "call-1");
        assert_eq!(map.get("x-freecode-index-surface").unwrap(), "tui-v2");

        let mut empty = HeaderMap::new();
        empty.insert(
            "x-freecode-index-surface",
            HeaderValue::from_static("desktop"),
        );
        let map: HeaderMap = proxy_headers(&empty, &Operation::Placement("index-view"))
            .into_iter()
            .collect();
        assert_eq!(map.get("x-freecode-index-surface").unwrap(), "desktop");
        assert!(map.get("x-freecode-conversation").is_none());
        assert!(map.get("x-freecode-tool-call").is_none());

        let map: HeaderMap = proxy_headers(&empty, &Operation::Placement("fill"))
            .into_iter()
            .collect();
        assert!(map.get("x-freecode-index-surface").is_none());
    }

    #[test]
    fn placement_204_becomes_ok_json() {
        let response = workspace_response(
            &Operation::Placement("impression"),
            (StatusCode::NO_CONTENT, HeaderMap::new(), Bytes::new()),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json"
        );

        let response = workspace_response(
            &Operation::GravityIndex,
            (StatusCode::NO_CONTENT, HeaderMap::new(), Bytes::new()),
        );
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}
