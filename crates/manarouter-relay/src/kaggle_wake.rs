//! Starting a Kaggle serve directly from the relay when a client request finds it down.
//!
//! A Kaggle serve is a notebook kernel that publishes a quick tunnel. When the kernel ends the
//! tunnel dies with it, and re-dialling a dead tunnel wakes nothing. This module talks directly to
//! Kaggle's hosted MCP server (`https://www.kaggle.com/mcp`) using the account credential from the
//! relay's vault and the provider's recorded `serve` metadata — with no conductor hop in between.
//!
//! Two properties matter and are both tested here:
//!
//! 1. A burst of client requests submits **one** kernel. The per-provider interval prevents this
//!    process from submitting twice inside [`MIN_DEPLOY_INTERVAL`].
//! 2. A wake that cannot work says so once and leaves behaviour exactly as it was: non-Kaggle
//!    platform, missing `serve` record, incomplete job, or missing credential all return
//!    [`WakeOutcome::NoBundle`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mr_core::lane::kaggle::{
    classify_tool_result, create_session_request, first_text_content, mcp_tool_call,
    parse_mcp_response, McpReply, ToolOutcome, MAX_SESSION_TIMEOUT_SECONDS, MCP_ENDPOINT,
    TOOL_CREATE_SESSION, TOOL_SAVE_NOTEBOOK,
};
use mr_core::lane::serve::{
    render_serve_script, serve_kernel_slug, serve_notebook_request, ServeJob,
};
use serde_json::Value;

use crate::modal_wake::{WakeOutcome, MIN_DEPLOY_INTERVAL};

/// How long one MCP call may take.
const MCP_TIMEOUT: Duration = Duration::from_secs(90);

/// The most bytes of one MCP reply this module will buffer.
const MAX_MCP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// `Accept` header required by Kaggle's Streamable HTTP MCP endpoint.
const MCP_ACCEPT: &str = "application/json, text/event-stream";

/// Per-provider bookkeeping, so a burst of requests is one wake.
#[derive(Debug, Default)]
struct ProviderState {
    last_wake: Mutex<Option<Instant>>,
}

/// The process's direct Kaggle waker.
#[derive(Debug)]
pub struct KaggleWaker {
    endpoint: String,
    providers: Mutex<HashMap<String, Arc<ProviderState>>>,
}

impl Default for KaggleWaker {
    fn default() -> Self {
        Self::new()
    }
}

impl KaggleWaker {
    /// A waker aimed straight at Kaggle's hosted MCP server.
    pub fn new() -> Self {
        Self::on_endpoint(MCP_ENDPOINT)
    }

    /// Build a waker targeting a specific MCP endpoint URL (used by offline tests).
    pub(crate) fn on_endpoint(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            providers: Mutex::default(),
        }
    }

    fn provider_state(&self, provider_id: &str) -> Arc<ProviderState> {
        let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            providers
                .entry(provider_id.to_owned())
                .or_insert_with(|| Arc::new(ProviderState::default())),
        )
    }

    /// Submit this provider's serve kernel straight to Kaggle MCP.
    ///
    /// `platform` is the provider's rental platform. Anything but `kaggle` is
    /// [`WakeOutcome::NoBundle`]. `serve` is the provider's `extra["serve"]` record, and
    /// `token` is the Kaggle `KGAT_` bearer token resolved from the relay's vault.
    pub async fn wake(
        &self,
        provider_id: &str,
        platform: Option<&str>,
        serve: Option<&Value>,
        token: Option<&str>,
    ) -> WakeOutcome {
        if platform != Some("kaggle") {
            return WakeOutcome::NoBundle;
        }
        let Some(serve) = serve else {
            tracing::info!(
                provider = provider_id,
                "not waking: provider carries no serve record"
            );
            return WakeOutcome::NoBundle;
        };
        let Some(token) = token.filter(|t| !t.trim().is_empty()) else {
            tracing::info!(
                provider = provider_id,
                "not waking: no Kaggle credential is stored for this serve account"
            );
            return WakeOutcome::NoBundle;
        };
        let (slug, save_request) = match build_serve_request(serve) {
            Ok(built) => built,
            Err(reason) => {
                tracing::info!(
                    provider = provider_id,
                    %reason,
                    "not waking: serve record cannot be rendered into a Kaggle kernel"
                );
                return WakeOutcome::NoBundle;
            }
        };

        let state = self.provider_state(provider_id);
        {
            let mut last = state.last_wake.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = *last {
                if at.elapsed() < MIN_DEPLOY_INTERVAL {
                    return WakeOutcome::RecentDeploy;
                }
            }
            // Mark before the network call so a slow MCP answer cannot admit a duplicate submit.
            *last = Some(Instant::now());
        }

        match submit_serve_directly(&self.endpoint, token, &slug, save_request).await {
            Ok(()) => {
                tracing::info!(provider = provider_id, %slug, "submitted Kaggle serve directly from relay");
                WakeOutcome::Waking
            }
            Err(reason) => {
                tracing::info!(
                    provider = provider_id,
                    %slug,
                    %reason,
                    "not waking: Kaggle MCP did not accept the serve"
                );
                // Release the interval so a transient failure can be retried.
                let mut last = state.last_wake.lock().unwrap_or_else(|e| e.into_inner());
                *last = None;
                WakeOutcome::NoBundle
            }
        }
    }
}

/// Extract the Kaggle `serve` account id from a provider's `extra["serve"]` record.
pub(crate) fn serve_account(serve: Option<&Value>) -> Option<&str> {
    serve
        .and_then(|s| s.get("account"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// Build `(full_slug, save_notebook_request)` from a provider's `extra["serve"]` record.
fn build_serve_request(serve: &Value) -> Result<(String, Value), String> {
    let platform = serve.get("platform").and_then(Value::as_str).unwrap_or("");
    if platform != "kaggle" {
        return Err(format!("serve record targets `{platform}`, not kaggle"));
    }
    let username = serve
        .get("username")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "serve record names no username".to_owned())?;
    let model_file = serve
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "serve record names no model".to_owned())?;
    let deadline_secs = serve
        .get("deadline_secs")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_SESSION_TIMEOUT_SECONDS)
        .min(MAX_SESSION_TIMEOUT_SECONDS);
    let mut job_map = serde_json::Map::new();
    job_map.insert(
        "model_file".to_owned(),
        Value::String(model_file.to_owned()),
    );
    for key in [
        "model_repo",
        "draft_repo",
        "draft_file",
        "ctx",
        "idle_secs",
        "spec_type",
        "spec_draft_n_max",
        "parallel",
        "kv_type",
        "extra_args",
        "gpu_index",
        "llama_repo",
        "llama_ref",
    ] {
        if let Some(val) = serve.get(key).filter(|v| !v.is_null()) {
            job_map.insert(key.to_owned(), val.clone());
        }
    }
    let job: ServeJob = serde_json::from_value(Value::Object(job_map))
        .map_err(|e| format!("invalid serve job fields: {e}"))?;
    job.validate()?;
    let script = render_serve_script(&job)?;
    let slug = format!("{}/{}", username.trim(), serve_kernel_slug(model_file));
    let request = serve_notebook_request(&job, &slug, &script, deadline_secs)?;
    Ok((slug, request))
}

async fn submit_serve_directly(
    endpoint: &str,
    token: &str,
    slug: &str,
    save_request: Value,
) -> Result<(), String> {
    let saved = mcp_call(endpoint, token, TOOL_SAVE_NOTEBOOK, save_request).await?;
    if let Some(refusal) = save_notebook_refusal(&saved) {
        return Err(format!("Kaggle refused notebook save: {refusal}"));
    }
    let start_request =
        create_session_request(slug, "python", "script", Some("NVIDIA_TESLA_T4"), true);
    mcp_call(endpoint, token, TOOL_CREATE_SESSION, start_request).await?;
    Ok(())
}

fn save_notebook_refusal(result: &Value) -> Option<String> {
    let text = first_text_content(result)?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let has_error = parsed
        .get("hasError")
        .or_else(|| parsed.get("has_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_error {
        return None;
    }
    let message = parsed
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Kaggle returned hasError=true");
    Some(message.to_owned())
}

async fn mcp_call(
    endpoint: &str,
    token: &str,
    tool: &str,
    request: Value,
) -> Result<Value, String> {
    use http_body_util::BodyExt;
    let payload = serde_json::to_vec(&mcp_tool_call(tool, request))
        .map_err(|e| format!("could not encode MCP request: {e}"))?;
    let client = crate::jobs::rental_client()?;
    let http_request = hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri(endpoint)
        .header(
            hyper::header::USER_AGENT,
            "Mozilla/5.0 (compatible; Manarouter)",
        )
        .header(hyper::header::ACCEPT, MCP_ACCEPT)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .header(hyper::header::AUTHORIZATION, format!("Bearer {token}"))
        .body(http_body_util::Full::new(hyper::body::Bytes::from(payload)))
        .map_err(|e| format!("could not build MCP request: {e}"))?;
    let response = tokio::time::timeout(MCP_TIMEOUT, client.request(http_request))
        .await
        .map_err(|_| {
            format!(
                "{endpoint} did not answer within {}s",
                MCP_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("could not reach {endpoint}: {e}"))?;
    let status = response.status();
    // Capped like the other rental calls: the reply is a small JSON-RPC envelope, so a body past
    // the cap is a misbehaving endpoint, not something to buffer whole.
    let collected = tokio::time::timeout(
        MCP_TIMEOUT,
        http_body_util::Limited::new(response.into_body(), MAX_MCP_RESPONSE_BYTES).collect(),
    )
    .await
    .map_err(|_| {
        format!(
            "{endpoint} did not finish answering within {}s",
            MCP_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| format!("could not read MCP response: {e}"))?
    .to_bytes();
    if !status.is_success() {
        let snippet: String = String::from_utf8_lossy(&collected)
            .chars()
            .take(300)
            .collect();
        return Err(format!("{endpoint} answered {status}: {snippet}"));
    }
    let text = String::from_utf8_lossy(&collected);
    match parse_mcp_response(&text).map_err(|e| format!("unparseable MCP reply: {e}"))? {
        McpReply::Error { code, message } => Err(format!("MCP error {code}: {message}")),
        McpReply::Result { result, .. } => match classify_tool_result(&result) {
            ToolOutcome::Unauthenticated => Err("Kaggle rejected the bearer token".to_owned()),
            ToolOutcome::Failed(msg) => Err(format!("Kaggle tool error: {msg}")),
            ToolOutcome::Ok(value) => Ok(value),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, extract::State, http::HeaderMap, routing::post, Router};
    use std::sync::Mutex as StdMutex;

    type RecordedCall = (String, Option<String>, Value);

    #[derive(Clone, Default)]
    struct Recorded {
        calls: Arc<StdMutex<Vec<RecordedCall>>>,
        fail: bool,
    }

    async fn mock_mcp(
        State(state): State<Recorded>,
        headers: HeaderMap,
        body: Bytes,
    ) -> (axum::http::StatusCode, String) {
        if state.fail {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "boom".to_owned(),
            );
        }
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let tool = parsed
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        state
            .calls
            .lock()
            .unwrap()
            .push((tool.clone(), auth, parsed));
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{ "type": "text", "text": "{\"slug\":\"alice/serve-model\",\"hasError\":false,\"kernelSessionId\":42}" }]
            }
        });
        (axum::http::StatusCode::OK, format!("data: {payload}\n\n"))
    }

    fn sample_serve() -> Value {
        serde_json::json!({
            "platform": "kaggle",
            "account": "kaggle-main",
            "username": "alice",
            "model_repo": "bartowski/Tiny-GGUF",
            "model": "tiny-Q4_K_M.gguf",
            "spec_type": "none"
        })
    }

    #[tokio::test]
    async fn direct_wake_calls_kaggle_mcp_and_dedupes() {
        let recorded = Recorded::default();
        let app = Router::new()
            .route("/mcp", post(mock_mcp))
            .with_state(recorded.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let waker = KaggleWaker::on_endpoint(format!("http://{addr}/mcp"));
        let serve = sample_serve();

        let first = waker
            .wake("prov-1", Some("kaggle"), Some(&serve), Some("KGAT_secret"))
            .await;
        assert_eq!(first, WakeOutcome::Waking);

        // Second request inside the dedupe window joins the first without calling MCP again.
        let second = waker
            .wake("prov-1", Some("kaggle"), Some(&serve), Some("KGAT_secret"))
            .await;
        assert_eq!(second, WakeOutcome::RecentDeploy);

        let calls = recorded.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, TOOL_SAVE_NOTEBOOK);
        assert_eq!(calls[0].1.as_deref(), Some("Bearer KGAT_secret"));
        assert_eq!(calls[1].0, TOOL_CREATE_SESSION);
        assert_eq!(calls[1].1.as_deref(), Some("Bearer KGAT_secret"));
    }

    #[tokio::test]
    async fn non_kaggle_and_missing_inputs_return_no_bundle() {
        let waker = KaggleWaker::on_endpoint("http://127.0.0.1:9/mcp");
        let serve = sample_serve();
        assert_eq!(
            waker
                .wake("prov-1", Some("modal"), Some(&serve), Some("KGAT_secret"))
                .await,
            WakeOutcome::NoBundle
        );
        assert_eq!(
            waker
                .wake("prov-1", Some("kaggle"), None, Some("KGAT_secret"))
                .await,
            WakeOutcome::NoBundle
        );
        assert_eq!(
            waker
                .wake("prov-1", Some("kaggle"), Some(&serve), None)
                .await,
            WakeOutcome::NoBundle
        );
    }

    #[tokio::test]
    async fn failed_wake_releases_dedupe_window() {
        let recorded = Recorded {
            fail: true,
            ..Default::default()
        };
        let app = Router::new()
            .route("/mcp", post(mock_mcp))
            .with_state(recorded);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let waker = KaggleWaker::on_endpoint(format!("http://{addr}/mcp"));
        let serve = sample_serve();
        let first = waker
            .wake("prov-1", Some("kaggle"), Some(&serve), Some("KGAT_secret"))
            .await;
        assert_eq!(first, WakeOutcome::NoBundle);
        assert!(waker
            .provider_state("prov-1")
            .last_wake
            .lock()
            .unwrap()
            .is_none());
    }
}
