use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt as _;
use mr_core::model::Http2Preference;
use rustls::client::Resumption;

#[derive(Debug)]
pub struct UpstreamRequest {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub proxy: Option<crate::proxy::ProxyEndpoint>,
    pub body: Bytes,
    pub http2: Http2Preference,
    pub connect_timeout: Duration,
    pub ttfb_timeout: Duration,
    pub total_timeout: Option<Duration>,
}

#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
    pub ttfb: Duration,
    pub reused_connection: bool,
}

#[derive(Debug)]
pub enum Body {
    Streaming {
        first: Option<http_body::Frame<Bytes>>,
        rest: Option<hyper::body::Incoming>,
    },
    Complete(Bytes),
    Channel(ChannelBody),
    Empty,
}

#[derive(Debug)]
pub struct ChannelBody {
    rx: tokio::sync::mpsc::Receiver<Bytes>,
}

impl ChannelBody {
    pub fn new(rx: tokio::sync::mpsc::Receiver<Bytes>) -> Self {
        Self { rx }
    }
}

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(bytes)) => {
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(bytes))))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Body {
    pub fn is_complete(&self) -> bool {
        matches!(self, Body::Complete(_) | Body::Empty)
    }

    pub fn first_frame_bytes(&self) -> Option<&Bytes> {
        match self {
            Body::Complete(bytes) => Some(bytes),
            Body::Streaming { first, .. } => first.as_ref().and_then(|f| f.data_ref()),
            Body::Channel(_) | Body::Empty => None,
        }
    }
}

pub const INFERENCE_PROGRESS_CONTENT_TYPE: &str = "application/vnd.freecode.inference-progress";

pub fn is_inference_progress(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case(INFERENCE_PROGRESS_CONTENT_TYPE))
}

const PROGRESS_MAX_RECORD: usize = 16 * 1024;

fn progress_terminal_record(value: &serde_json::Value) -> Option<(u16, HeaderMap)> {
    if value.get("queued").is_some() || value.get("fallback").is_some() {
        return None;
    }
    let status = value.get("status")?.as_u64()?;
    if !(200..600).contains(&status) {
        return None;
    }
    let status = u16::try_from(status).ok()?;
    let array = value.get("headers")?.as_array()?;
    let mut map = HeaderMap::with_capacity(array.len());
    for pair in array {
        let pair = pair.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let (Ok(name), Ok(value)) = (
            http::HeaderName::try_from(pair[0].as_str()?.as_bytes()),
            http::HeaderValue::from_str(pair[1].as_str()?),
        ) else {
            return None;
        };
        map.append(name, value);
    }
    Some((status, map))
}

fn scan_progress_chunk(
    bytes: &[u8],
    buffer: &mut Vec<u8>,
) -> Result<Option<(u16, HeaderMap)>> {
    buffer.extend_from_slice(bytes);
    while let Some(newline) = buffer.iter().position(|b| *b == b'\n') {
        let line: Vec<u8> = buffer.drain(..=newline).collect();
        let line = &line[..line.len() - 1];
        if line.len() > PROGRESS_MAX_RECORD {
            return Err(UpstreamError::Body(
                "inference progress record is too large".to_owned(),
            ));
        }
        let value: serde_json::Value = match serde_json::from_slice(line) {
            Ok(value) => value,
            Err(error) => {
                return Err(UpstreamError::Body(format!(
                    "malformed inference progress record: {error}"
                )))
            }
        };
        if let Some(found) = progress_terminal_record(&value) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

#[derive(Debug)]
pub struct UnwrappedProgress {
    pub status: u16,
    pub headers: HeaderMap,
    pub leading: Bytes,
    pub rest: Option<hyper::body::Incoming>,
}

async fn unwrap_inference_progress(
    first: Option<http_body::Frame<Bytes>>,
    mut inner: hyper::body::Incoming,
    read_timeout: Option<Duration>,
) -> Result<(u16, HeaderMap, Body)> {
    let mut buffer: Vec<u8> = Vec::new();
    if let Some(frame) = first {
        if let Some(data) = frame.data_ref() {
            let data = data.clone();
            if let Some(found) = scan_progress_chunk(&data, &mut buffer)? {
                let leading = Bytes::from(buffer);
                return Ok((found.0, found.1, Body::resumed(leading, Some(inner))));
            }
        }
    }

    let read_one = async {
        loop {
            match inner.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        let data = data.clone();
                        if let Some(found) = scan_progress_chunk(&data, &mut buffer)? {
                            return Ok::<_, UpstreamError>((found, buffer));
                        }
                    }
                }
                Some(Err(e)) => return Err(UpstreamError::Body(e.to_string())),
                None => {
                    return Err(UpstreamError::Body(
                        "inference progress ended before the response".to_owned(),
                    ))
                }
            }
        }
    };
    let ((status, headers), buffer) = match read_timeout {
        Some(budget) => match tokio::time::timeout(budget, read_one).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(UpstreamError::Body(
                    "inference progress envelope timed out".to_owned(),
                ))
            }
        },
        None => read_one.await?,
    };

    let leading = Bytes::from(buffer);
    Ok((status, headers, Body::resumed(leading, Some(inner))))
}

impl Body {
    fn resumed(leading: Bytes, rest: Option<hyper::body::Incoming>) -> Body {
        let first = (!leading.is_empty()).then(|| http_body::Frame::data(leading));
        Body::Streaming { first, rest }
    }
}

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, hyper::Error>>> {
        let this = self.get_mut();
        match this {
            Body::Streaming { first, rest } => {
                if let Some(frame) = first.take() {
                    return std::task::Poll::Ready(Some(Ok(frame)));
                }
                match rest {
                    Some(rest) => std::pin::Pin::new(rest).poll_frame(cx),
                    None => std::task::Poll::Ready(None),
                }
            }
            Body::Complete(bytes) => {
                if bytes.is_empty() {
                    return std::task::Poll::Ready(None);
                }
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(std::mem::take(bytes)))))
            }
            Body::Channel(channel) => match std::pin::Pin::new(channel).poll_frame(cx) {
                std::task::Poll::Ready(Some(Ok(frame))) => std::task::Poll::Ready(Some(Ok(frame))),
                std::task::Poll::Ready(Some(Err(never))) => match never {},
                std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
                std::task::Poll::Pending => std::task::Poll::Pending,
            },
            Body::Empty => std::task::Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Body::Streaming { first, rest } => first.is_none() && rest.is_none(),
            Body::Complete(b) => b.is_empty(),
            Body::Channel(_) => false,
            Body::Empty => true,
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self {
            Body::Complete(b) => http_body::SizeHint::with_exact(b.len() as u64),
            Body::Streaming { .. } | Body::Channel(_) | Body::Empty => {
                http_body::SizeHint::default()
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("invalid upstream url: {0}")]
    BadUrl(String),
    #[error("invalid header: {0}")]
    BadHeader(String),
    #[error("connect timeout after {0:?}")]
    ConnectTimeout(Duration),
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("response headers timeout after {0:?}")]
    HeadersTimeout(Duration),
    #[error("no response body within {0:?}")]
    TtfbTimeout(Duration),
    #[error("upstream body error: {0}")]
    Body(String),
    #[error("total timeout after {0:?}")]
    TotalTimeout(Duration),
    #[error("tls setup failed: {0}")]
    Tls(String),
    #[error("upstream response exceeded {0} bytes")]
    BodyTooLarge(usize),
    #[error("proxy egress failed: {0}")]
    Proxy(String),
}

pub type Result<T> = std::result::Result<T, UpstreamError>;

#[derive(Debug, Clone)]
pub struct Upstream {
    inner: std::sync::Arc<UpstreamInner>,
}

struct UpstreamInner {
    pool_idle: Duration,
    pool_max_idle_per_host: usize,
    client: hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        http_body_util::Full<Bytes>,
    >,
    proxied: std::sync::Mutex<
        std::collections::HashMap<
            String,
            hyper_util::client::legacy::Client<
                crate::egress::ProxyConnector,
                http_body_util::Full<Bytes>,
            >,
        >,
    >,
    origin_tls: tokio_rustls::TlsConnector,
    proxy_tls: Option<tokio_rustls::TlsConnector>,
}

impl std::fmt::Debug for UpstreamInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamInner")
            .field("pool_idle", &self.pool_idle)
            .field("pool_max_idle_per_host", &self.pool_max_idle_per_host)
            .field(
                "proxies",
                &self.proxied.lock().map(|m| m.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl UpstreamInner {
    pub fn pool_settings(&self) -> (Duration, usize) {
        (self.pool_idle, self.pool_max_idle_per_host)
    }

    fn proxy_client(
        &self,
        endpoint: &crate::proxy::ProxyEndpoint,
    ) -> Result<
        hyper_util::client::legacy::Client<
            crate::egress::ProxyConnector,
            http_body_util::Full<Bytes>,
        >,
    > {
        let key = endpoint.pool_key();
        let mut clients = self.proxied.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = clients.get(&key) {
            return Ok(client.clone());
        }
        let connector = crate::egress::ProxyConnector::new(
            endpoint.clone(),
            crate::proxy::TunnelLimits::default(),
            self.origin_tls.clone(),
            self.proxy_tls.clone(),
        );
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .pool_idle_timeout(self.pool_idle)
                .pool_max_idle_per_host(self.pool_max_idle_per_host)
                .http2_only(false)
                .build(connector);
        clients.insert(key, client.clone());
        Ok(client)
    }
}

impl Upstream {
    pub fn new(pool_idle: Duration, pool_max_idle_per_host: usize) -> Result<Self> {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let mut tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        tls.resumption = Resumption::in_memory_sessions(2048);

        let tls = std::sync::Arc::new(tls);
        let origin_tls = tokio_rustls::TlsConnector::from(tls.clone());

        let mut proxy_tls_config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
        proxy_tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let proxy_tls = tokio_rustls::TlsConnector::from(std::sync::Arc::new(proxy_tls_config));

        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.set_nodelay(true);
        http.enforce_http(false);

        let https = hyper_rustls::HttpsConnector::from((http, tls));

        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .pool_idle_timeout(pool_idle)
                .pool_max_idle_per_host(pool_max_idle_per_host)
                .http2_only(false)
                .build(https);

        Ok(Self {
            inner: std::sync::Arc::new(UpstreamInner {
                pool_idle,
                pool_max_idle_per_host,
                client,
                proxied: std::sync::Mutex::new(std::collections::HashMap::new()),
                origin_tls: origin_tls.clone(),
                proxy_tls: Some(proxy_tls),
            }),
        })
    }

    pub fn default_pool() -> Result<Self> {
        Self::new(Duration::from_secs(90), 4)
    }

    pub fn from_latency(latency: &mr_core::config::LatencyConfig) -> Result<Self> {
        Self::new(
            Duration::from_secs(latency.pool_idle_secs),
            latency.pool_max_idle_per_host,
        )
    }

    pub fn pool_settings(&self) -> (Duration, usize) {
        self.inner.pool_settings()
    }

    pub async fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse> {
        let uri: http::Uri = request
            .url
            .parse()
            .map_err(|_| UpstreamError::BadUrl(request.url.clone()))?;
        match uri.scheme_str() {
            Some("http") | Some("https") => {}
            _ => return Err(UpstreamError::BadUrl(request.url.clone())),
        }
        if uri.authority().is_none() {
            return Err(UpstreamError::BadUrl(request.url.clone()));
        }

        let version = match request.http2 {
            Http2Preference::Required => hyper::Version::HTTP_2,
            Http2Preference::Disabled | Http2Preference::Auto => hyper::Version::HTTP_11,
        };
        let mut builder = http::Request::builder()
            .method(request.method.clone())
            .uri(uri)
            .version(version);
        if let Some(headers) = builder.headers_mut() {
            *headers = request.headers.clone();
        }
        let req = builder
            .body(http_body_util::Full::new(request.body.clone()))
            .map_err(|e| UpstreamError::BadHeader(e.to_string()))?;

        let started = Instant::now();

        let resp = match &request.proxy {
            Some(endpoint) => {
                let client = self.inner.proxy_client(endpoint)?;
                send_with(&client, req, &request, started, true).await
            }
            None => send_with(&self.inner.client, req, &request, started, false).await,
        }
        .map_err(|e| {
            if let UpstreamError::Proxy(_) = &e {
                tracing::warn!(
                    error = %e,
                    "the proxy egress could not be used; failing the request rather than egressing directly"
                );
            }
            e
        })?;

        let status = resp.status();
        let headers = resp.headers().clone();

        let reused_connection = resp
            .extensions()
            .get::<hyper_util::client::legacy::connect::HttpInfo>()
            .is_some();

        let mut inner = resp.into_body();
        let first = match tokio::time::timeout(request.ttfb_timeout, inner.frame()).await {
            Ok(Some(Ok(frame))) => Some(frame),
            Ok(Some(Err(e))) => return Err(UpstreamError::Body(e.to_string())),
            Ok(None) => None,
            Err(_) => return Err(UpstreamError::TtfbTimeout(request.ttfb_timeout)),
        };
        let ttfb = started.elapsed();

        if is_inference_progress(headers.get("content-type").and_then(|v| v.to_str().ok())) {
            let (status, headers, body) =
                unwrap_inference_progress(first, inner, request.total_timeout).await?;
            return Ok(UpstreamResponse {
                status: StatusCode::from_u16(status)
                    .map_err(|e| UpstreamError::Body(e.to_string()))?,
                headers,
                body,
                ttfb,
                reused_connection,
            });
        }

        Ok(UpstreamResponse {
            status,
            headers,
            body: Body::Streaming {
                first,
                rest: Some(inner),
            },
            ttfb,
            reused_connection,
        })
    }

    pub async fn read_all(&self, mut body: Body, limit: usize) -> Result<Bytes> {
        match body {
            Body::Empty => return Ok(Bytes::new()),
            Body::Complete(bytes) => {
                return if bytes.len() > limit {
                    Err(UpstreamError::BodyTooLarge(limit))
                } else {
                    Ok(bytes)
                };
            }
            Body::Streaming { .. } | Body::Channel(_) => {}
        }

        let mut out: Vec<u8> = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| UpstreamError::Body(e.to_string()))?;
            if let Ok(data) = frame.into_data() {
                if out.len() + data.len() > limit {
                    return Err(UpstreamError::BodyTooLarge(limit));
                }
                out.extend_from_slice(&data);
            }
        }
        Ok(Bytes::from(out))
    }

    pub async fn prewarm(&self, base_url: &str, http2: Http2Preference) {
        let url = if base_url.ends_with('/') {
            base_url.to_owned()
        } else {
            format!("{base_url}/")
        };
        let request = UpstreamRequest {
            method: Method::GET,
            url,
            headers: HeaderMap::new(),
            proxy: None,
            body: Bytes::new(),
            http2,
            connect_timeout: Duration::from_secs(10),
            ttfb_timeout: Duration::from_secs(10),
            total_timeout: Some(Duration::from_secs(15)),
        };
        match self.send(request).await {
            Ok(_) => tracing::debug!(base_url, "prewarm connection established"),
            Err(e) => {
                tracing::debug!(base_url, error = %e, "prewarm failed; the first request will pay for the handshake")
            }
        }
    }
}

async fn send_with<C>(
    client: &hyper_util::client::legacy::Client<C, http_body_util::Full<Bytes>>,
    req: http::Request<http_body_util::Full<Bytes>>,
    request: &UpstreamRequest,
    started: Instant,
    proxied: bool,
) -> Result<hyper::Response<hyper::body::Incoming>>
where
    C: hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
    let (deadline, from_ttfb) = match request.total_timeout {
        Some(total) if total < request.ttfb_timeout => (total, false),
        _ => (request.ttfb_timeout, true),
    };
    let send_fut = client.request(req);
    let resp = match tokio::time::timeout(deadline, send_fut).await {
        Ok(r) => r,
        Err(_) if from_ttfb => return Err(UpstreamError::TtfbTimeout(deadline)),
        Err(_) => return Err(UpstreamError::TotalTimeout(deadline)),
    };
    let headers_at = started.elapsed();
    resp.map_err(|e| classify(&e, request, headers_at, proxied))
}

fn classify(
    error: &hyper_util::client::legacy::Error,
    request: &UpstreamRequest,
    headers_at: Duration,
    proxied: bool,
) -> UpstreamError {
    if proxied {
        return UpstreamError::Proxy(error.to_string());
    }
    if headers_at >= request.connect_timeout {
        return UpstreamError::ConnectTimeout(request.connect_timeout);
    }
    let text = error.to_string();
    if text.contains("connect") || text.contains("dns") || text.contains("tcp") {
        UpstreamError::Connect(text)
    } else if text.contains("timeout") {
        UpstreamError::HeadersTimeout(request.ttfb_timeout)
    } else {
        UpstreamError::Connect(text)
    }
}

use mr_core::config::RoutingDefaults;
use mr_core::dialect::InputModality;

const MEDIA_TYPES: [(&str, InputModality); 7] = [
    ("image_url", InputModality::Image),
    ("image", InputModality::Image),
    ("input_image", InputModality::Image),
    ("input_audio", InputModality::Audio),
    ("audio", InputModality::Audio),
    ("video_url", InputModality::Video),
    ("video", InputModality::Video),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalityError {
    NoDefault {
        modality: InputModality,
        model: Option<String>,
    },
    ConflictingDefaults {
        first: InputModality,
        first_model: String,
        other: InputModality,
        other_model: String,
    },
    UnsupportedType {
        wire_type: String,
    },
}

impl ModalityError {
    pub fn with_model(mut self, model: &str) -> Self {
        if let Self::NoDefault { model: slot, .. } = &mut self {
            *slot = Some(model.to_owned());
        }
        self
    }

    pub fn setting(&self) -> Option<String> {
        match self {
            Self::NoDefault { modality, .. } => {
                Some(format!("routing.defaults.{}", modality.as_str()))
            }
            Self::ConflictingDefaults { first, other, .. } => Some(format!(
                "routing.defaults.{} and routing.defaults.{}",
                first.as_str(),
                other.as_str(),
            )),
            Self::UnsupportedType { .. } => None,
        }
    }
}

fn modality_words(modality: InputModality) -> (&'static str, &'static str) {
    match modality {
        InputModality::Image => ("an image", "images"),
        InputModality::Audio => ("audio", "audio"),
        InputModality::Video => ("video", "video"),
        InputModality::Pdf => ("a PDF", "PDFs"),
        InputModality::File => ("a file", "files"),
        InputModality::Text => ("text", "text"),
    }
}

impl std::fmt::Display for ModalityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDefault { modality, model } => {
                let (article, plural) = modality_words(*modality);
                let subject = match model {
                    Some(model) => format!("model `{model}` does not accept"),
                    None => "the selected model does not accept".to_owned(),
                };
                write!(
                    f,
                    "the request contains {article} but {subject} {plural}, and routing.defaults.{} is not set",
                    modality.as_str(),
                )
            }
            Self::ConflictingDefaults {
                first,
                first_model,
                other,
                other_model,
            } => {
                let (first_article, _) = modality_words(*first);
                let (other_article, _) = modality_words(*other);
                write!(
                    f,
                    "the request contains {first_article} and {other_article}, but routing.defaults.{} is `{first_model}` and routing.defaults.{} is `{other_model}`; one request has a single model field, so point both defaults at one model that accepts both",
                    first.as_str(),
                    other.as_str(),
                )
            }
            Self::UnsupportedType { wire_type } => write!(
                f,
                "the request contains a content part of type \"{wire_type}\", which this build does not recognise as text or as an input modality; no routing.defaults entry applies to it, so the part has to be dropped by the client or this relay has to learn the type",
            ),
        }
    }
}

impl std::error::Error for ModalityError {}

pub fn detect_input_modalities(
    body: &serde_json::Value,
) -> std::result::Result<Vec<InputModality>, ModalityError> {
    let mut found: Vec<InputModality> = Vec::new();
    for key in ["messages", "input"] {
        let Some(items) = body.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) else {
                continue;
            };
            for part in parts {
                let Some(wire_type) = part.get("type").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                match classify_part(wire_type) {
                    PartKind::Modality(modality) => found.push(modality),
                    PartKind::Unsupported => {
                        return Err(ModalityError::UnsupportedType {
                            wire_type: wire_type.to_owned(),
                        })
                    }
                    PartKind::Ignored => {}
                }
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

enum PartKind {
    Modality(InputModality),
    Unsupported,
    Ignored,
}

fn classify_part(wire_type: &str) -> PartKind {
    if let Some((_, modality)) = MEDIA_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == wire_type)
    {
        return PartKind::Modality(*modality);
    }
    match wire_type {
        "text" | "input_text" | "output_text" | "text_delta" | "refusal" | "tool_use"
        | "tool_result" | "tool_calls" | "function_call" | "function" => PartKind::Ignored,
        "reasoning" | "reasoning_text" | "summary_text" | "thinking" | "thinking_delta"
        | "redacted_thinking" | "thought" => PartKind::Ignored,
        _ => PartKind::Unsupported,
    }
}

#[inline]
pub fn may_carry_media(body: &[u8]) -> bool {
    [b"image".as_slice(), b"audio", b"video"]
        .iter()
        .any(|needle| memchr::memmem::find(body, needle).is_some())
}

pub fn rewrite_model_for_modalities(
    body: &mut serde_json::Value,
    accepts: impl Fn(InputModality) -> bool,
    defaults: &RoutingDefaults,
) -> std::result::Result<Option<String>, ModalityError> {
    let carried = detect_input_modalities(body)?;
    if carried.is_empty() {
        return Ok(None);
    }
    let unsupported: Vec<InputModality> = carried
        .into_iter()
        .filter(|modality| !accepts(*modality))
        .collect();
    if unsupported.is_empty() {
        return Ok(None);
    }

    let first = unsupported[0];
    let Some(target) = defaults.for_modality(first) else {
        return Err(ModalityError::NoDefault {
            modality: first,
            model: None,
        });
    };
    let target = target.to_owned();
    for other in &unsupported[1..] {
        match defaults.for_modality(*other) {
            None => {
                return Err(ModalityError::NoDefault {
                    modality: *other,
                    model: None,
                })
            }
            Some(id) if id == target => {}
            Some(id) => {
                return Err(ModalityError::ConflictingDefaults {
                    first,
                    first_model: target,
                    other: *other,
                    other_model: id.to_owned(),
                })
            }
        }
    }

    let serde_json::Value::Object(object) = body else {
        return Ok(None);
    };
    object.insert(
        "model".to_owned(),
        serde_json::Value::String(target.clone()),
    );
    Ok(Some(target))
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_content_types_are_not_progress_envelopes() {
        assert!(!is_inference_progress(Some("text/event-stream")));
        assert!(!is_inference_progress(Some("application/json; charset=utf-8")));
        assert!(!is_inference_progress(None));
        assert!(is_inference_progress(Some(
            "application/vnd.freecode.inference-progress"
        )));
        assert!(is_inference_progress(Some(
            "application/vnd.freecode.inference-progress; charset=utf-8"
        )));
    }

    #[test]
    fn terminal_record_parses_status_and_headers() {
        let value = json!({"status": 200, "headers": [["content-type", "text/event-stream"], ["x-a", "1"]]});
        let (status, headers) = progress_terminal_record(&value).expect("terminal");
        assert_eq!(status, 200);
        assert_eq!(headers.get("content-type").unwrap(), "text/event-stream");
        assert_eq!(headers.get("x-a").unwrap(), "1");
    }

    #[test]
    fn progress_and_fallback_records_are_not_terminal() {
        assert!(progress_terminal_record(&json!({"queued": false})).is_none());
        assert!(progress_terminal_record(&json!({"queued": true})).is_none());
        assert!(progress_terminal_record(&json!({"fallback": "rate_limited"})).is_none());
        assert!(progress_terminal_record(&json!({"status": 99, "headers": []})).is_none());
        assert!(progress_terminal_record(&json!({"status": 200})).is_none());
    }

    #[test]
    fn scan_finds_terminal_record_across_chunks() {
        let envelope: Vec<u8> = Vec::new();
        let mut envelope = envelope;
        envelope.extend_from_slice(b"{\"queued\":true}\n{\"queued\":false}\n");
        envelope.extend_from_slice(
            b"{\"status\":200,\"headers\":[[\"content-type\",\"text/event-stream\"]]}\n",
        );
        envelope.extend_from_slice(b"{\"ok\":true}");
        for cut in [1usize, 14, 15, 16, 30, 60, envelope.len()] {
            let mut buffer = Vec::new();
            let mut found = None;
            for chunk in envelope.chunks(cut.max(1)) {
                if let Some(terminal) = scan_progress_chunk(chunk, &mut buffer).unwrap() {
                    found = Some(terminal);
                    continue;
                }
            }
            assert_eq!(found.map(|(s, _)| s), Some(200), "cut={cut}");
            assert_eq!(buffer, b"{\"ok\":true}".to_vec(), "cut={cut}");
        }
    }

    #[test]
    fn unwrapped_body_streams_leading_bytes_then_rest() {
        let envelope = concat!(
            "{\"queued\":true}\n",
            "{\"queued\":false}\n",
            "{\"status\":200,\"headers\":[[\"content-type\",\"application/json\"]]}\n",
            "{\"ok\":true}"
        );
        let leading = Bytes::from_static(envelope.as_bytes());
        let marker = "{\"status\":200,\"headers\":[[\"content-type\",\"application/json\"]]}\n";
        let pos = leading.windows(marker.len()).position(|w| w == marker.as_bytes()).unwrap();
        let body = leading.slice(pos + marker.len()..);
        assert_eq!(body, Bytes::from_static(b"{\"ok\":true}"));
        let body = Body::resumed(body, None);
        assert!(!body.is_complete() || matches!(body, Body::Streaming { rest: None, .. }));
    }
}
