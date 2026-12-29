use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod faults;
pub use faults::{ErrorBody, Fault, FaultPatch};

const DEFAULT_CONTENT: &str = "Hello from mock-upstream.";

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub bind: IpAddr,
    pub port: u16,
    pub delay: Duration,
    pub fail: bool,
    pub retry_after_secs: u64,
    pub die_after: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 18080,
            delay: Duration::ZERO,
            fail: false,
            retry_after_secs: 1,
            die_after: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    Help(String),
    Usage(String),
}

const USAGE: &str = "usage: mock-upstream [--bind IP] [--port N] [--delay MS] [--fail] \
                     [--retry-after SECS] [--die-after N] [--help]";

pub fn parse_args<I, S>(args: I) -> Result<Options, Exit>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    let mut opts = Options::default();
    let mut i = 0usize;

    macro_rules! value {
        ($flag:literal) => {{
            let v = args
                .get(i)
                .cloned()
                .ok_or_else(|| Exit::Usage(format!("{} needs a value\n{USAGE}", $flag)))?;
            i += 1;
            v
        }};
    }

    while i < args.len() {
        let arg = args[i].clone();
        i += 1;
        match arg.as_str() {
            "-h" | "--help" => return Err(Exit::Help(format!("mock-upstream\n{USAGE}"))),
            "--bind" => {
                let v = value!("--bind");
                opts.bind = v.parse::<IpAddr>().map_err(|_| {
                    Exit::Usage(format!("--bind: {v:?} is not an IP address\n{USAGE}"))
                })?;
            }
            "--port" => {
                let v = value!("--port");
                opts.port = v.parse::<u16>().map_err(|_| {
                    Exit::Usage(format!("--port: {v:?} is not a port number\n{USAGE}"))
                })?;
            }
            "--delay" => {
                let v = value!("--delay");
                let ms = v.parse::<u64>().map_err(|_| {
                    Exit::Usage(format!(
                        "--delay: {v:?} is not a millisecond count\n{USAGE}"
                    ))
                })?;
                opts.delay = Duration::from_millis(ms);
            }
            "--fail" => opts.fail = true,
            "--retry-after" => {
                let v = value!("--retry-after");
                opts.retry_after_secs = v.parse::<u64>().map_err(|_| {
                    Exit::Usage(format!(
                        "--retry-after: {v:?} is not a second count\n{USAGE}"
                    ))
                })?;
            }
            "--die-after" => {
                let v = value!("--die-after");
                opts.die_after = v.parse::<usize>().map_err(|_| {
                    Exit::Usage(format!("--die-after: {v:?} is not a frame count\n{USAGE}"))
                })?;
            }
            other => return Err(Exit::Usage(format!("unknown flag {other:?}\n{USAGE}"))),
        }
    }
    Ok(opts)
}

pub struct Mock {
    pub opts: Options,
    fault: RwLock<Fault>,
    seq: AtomicU64,
}

impl Mock {
    fn new(opts: Options) -> Self {
        let fault = Fault {
            delay_ms: opts.delay.as_millis().min(u64::MAX as u128) as u64,
            status: if opts.fail {
                StatusCode::TOO_MANY_REQUESTS.as_u16()
            } else {
                0
            },
            retry_after_secs: if opts.fail { opts.retry_after_secs } else { 0 },
            fail_after_chunks: opts.die_after,
            ..Fault::default()
        };
        Self {
            opts,
            fault: RwLock::new(fault),
            seq: AtomicU64::new(1),
        }
    }

    fn current_fault(&self, headers: &HeaderMap) -> Fault {
        let base = self.fault.read().unwrap_or_else(|e| e.into_inner()).clone();
        headers
            .get("x-mock-fault")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| serde_json::from_str::<FaultPatch>(v).ok())
            .map(|patch| base.merge(&patch))
            .unwrap_or(base)
    }

    fn update_fault(&self, patch: FaultPatch) -> Fault {
        let mut fault = self.fault.write().unwrap_or_else(|e| e.into_inner());
        *fault = fault.merge(&patch);
        fault.clone()
    }
}

pub fn app(opts: Options) -> Router {
    let mock = Arc::new(Mock::new(opts));
    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/alpha/generate", post(commandcode_generate))
        .route("/v1/models", get(models))
        .route("/healthz", get(healthz))
        .route("/__control", post(control))
        .with_state(mock)
}

async fn control(State(mock): State<Arc<Mock>>, body: Bytes) -> Response {
    let patch: FaultPatch = match serde_json::from_slice(&body) {
        Ok(patch) => patch,
        Err(err) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid fault patch: {err}")}),
            )
        }
    };
    json_response(
        StatusCode::OK,
        serde_json::to_value(mock.update_fault(patch))
            .unwrap_or_else(|_| json!({"error":"serialization failed"})),
    )
}

async fn healthz() -> &'static str {
    "ok"
}

async fn commandcode_generate(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let fault = mock.current_fault(&headers);
    let _sequence = mock.seq.fetch_add(1, Ordering::Relaxed);
    let _model = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("params")?
                .get("model")?
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "mock-model".to_owned());
    if fault.forces_error() {
        let status = StatusCode::from_u16(fault.effective_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let envelope = faults::error_envelope(
            fault.error_body.resolve(),
            status.as_u16(),
            fault.content_or_default(),
            fault.retry_after_secs,
        );
        return json_response(
            status,
            serde_json::from_str(&envelope)
                .unwrap_or_else(|_| json!({"success":false,"error":{"message":"invalid configured error envelope"}})),
        );
    }
    if fault.ttfb_ms > 0 {
        tokio::time::sleep(Duration::from_millis(fault.ttfb_ms)).await;
    }
    let content = fault.content_or_default();
    let frames = [
        json!({"type":"text-delta","text":content}),
        json!({"type":"finish","finishReason":"stop","totalUsage":{"inputTokens":16,"outputTokens":8}}),
    ];
    let stream = futures_util::stream::iter(frames.into_iter().map(|event| {
        Ok::<Bytes, std::convert::Infallible>(Bytes::from(format!("data: {}\n\n", event)))
    }));
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    response
}

async fn models(State(_): State<std::sync::Arc<Mock>>) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "object": "list",
            "data": [
                { "id": "mock-model", "object": "model", "created": 0, "owned_by": "mock-upstream" }
            ],
        }),
    )
}

async fn chat_completions(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let fault = mock.current_fault(&headers);
    if fault.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(fault.delay_ms)).await;
    }
    if fault.forces_error() {
        let status = StatusCode::from_u16(fault.effective_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let envelope = faults::error_envelope(
            fault.error_body.resolve(),
            status.as_u16(),
            fault.content_or_default(),
            fault.retry_after_secs,
        );
        let mut resp = json_response(
            status,
            serde_json::from_str(&envelope).unwrap_or_else(
                |_| json!({"error":{"message":"invalid configured error envelope"}}),
            ),
        );
        if fault.retry_after_secs > 0 {
            if let Ok(v) = fault.retry_after_secs.to_string().parse() {
                resp.headers_mut().insert("retry-after", v);
            }
        }
        attach_echo_headers(resp, &headers, body.len())
    } else {
        respond(&mock, &headers, body, fault).await
    }
}

async fn respond(mock: &Mock, headers: &HeaderMap, body: Bytes, fault: Fault) -> Response {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return attach_echo_headers(
                json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": {
                            "message": format!("mock-upstream: body is not valid JSON: {e}"),
                            "type": "invalid_request_error",
                            "code": "invalid_json",
                            "param": null,
                        }
                    }),
                ),
                headers,
                body.len(),
            );
        }
    };

    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("mock-model");
    let wants_stream = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let id = format!("chatcmpl-mock-{}", mock.seq.fetch_add(1, Ordering::Relaxed));
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let resp = if wants_stream {
        sse_response(mock, &id, model, created, &fault).await
    } else {
        json_response(
            StatusCode::OK,
            json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": if fault.include_tool_call { json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_mock","type":"function","function":{"name":"mock_tool","arguments":"{}"}}]}) } else { json!({"role":"assistant","content":fault.content_or_default()}) },
                    "finish_reason": if fault.include_tool_call { "tool_calls" } else { "stop" },
                    "logprobs": null,
                }],
                "usage": { "prompt_tokens": 16, "completion_tokens": 8, "total_tokens": 24 },
                "echo": {
                    "model": model,
                    "body_len": body.len(),
                    "auth_prefix": auth_prefix(headers),
                },
            }),
        )
    };
    attach_echo_headers(resp, headers, body.len())
}

async fn sse_response(
    _mock: &Mock,
    id: &str,
    model: &str,
    created: u64,
    fault: &Fault,
) -> Response {
    let chunk = |delta: Value, finish: Value| -> String {
        format!(
            "data: {}\n\n",
            json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
            })
        )
    };

    if fault.ttfb_ms > 0 {
        tokio::time::sleep(Duration::from_millis(fault.ttfb_ms)).await;
    }
    let content = fault.content_or_default();
    let mut frames: Vec<String> = vec![
        chunk(json!({ "role": "assistant", "content": "" }), Value::Null),
        chunk(json!({ "content": content }), Value::Null),
        chunk(json!({}), json!("stop")),
        "data: [DONE]\n\n".to_string(),
    ];

    let die = fault.fail_after_chunks;
    let dying = die > 0 && die <= frames.len();
    if dying {
        frames.truncate(die);
    }

    let ok_items: Vec<Result<String, std::io::Error>> = frames.into_iter().map(Ok).collect();
    let stream = futures_util::stream::iter(ok_items);
    let body = if dying {
        let error = futures_util::stream::once(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "mock-upstream: --die-after reached",
            ))
        });
        Body::from_stream(stream.chain(error))
    } else {
        Body::from_stream(stream)
    };

    match Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(body)
    {
        Ok(resp) => resp,
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": { "message": "mock-upstream: failed to build the SSE response" } }),
        ),
    }
}

fn auth_prefix(headers: &HeaderMap) -> Option<String> {
    let value = headers
        .get("authorization")
        .or_else(|| headers.get("x-api-key"))?;
    let text = value.to_str().ok()?;
    let token = match text.get(..7) {
        Some(head) if head.eq_ignore_ascii_case("bearer ") => &text[7..],
        _ => text,
    };
    Some(token.chars().take(8).collect())
}

fn attach_echo_headers(mut resp: Response, headers: &HeaderMap, body_len: usize) -> Response {
    if let Ok(v) = body_len.to_string().parse() {
        resp.headers_mut().insert("x-mock-echo-body-len", v);
    }
    if let Some(prefix) = auth_prefix(headers) {
        if let Ok(v) = prefix.parse() {
            resp.headers_mut().insert("x-mock-auth-prefix", v);
        }
    }
    resp
}

fn json_response(status: StatusCode, body: Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    if let Ok(v) = "application/json".parse() {
        resp.headers_mut().insert("content-type", v);
    }
    resp
}
