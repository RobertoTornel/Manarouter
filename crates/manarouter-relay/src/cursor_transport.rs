use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use mr_dialects::cursor::{self, FrameDecoder, PreparedRun, RequestIdentity, StreamState};
use mr_dialects::{TranslateCtx, TranslateError};

pub const TOTAL_TIMEOUT: Duration = Duration::from_millis(cursor::STREAM_TIMEOUT_MS);

pub const GHOST_MODE_DEFAULT: bool = true;

const FIRST_ANSWER_GRACE: Duration = Duration::from_secs(5);

const MAX_ERROR_BODY: usize = 64 * 1024;

const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

const APPEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Request(String),

    #[error("{0}")]
    Config(String),

    #[error("cursor transport: {0}")]
    Transport(String),

    #[error(transparent)]
    Codec(#[from] cursor::CursorError),
}

#[derive(Debug, Clone)]
pub struct ExchangeRequest {
    pub origin: String,
    pub path: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl ExchangeRequest {
    fn header_map(&self) -> Result<HeaderMap, Error> {
        let mut map = HeaderMap::new();
        for (name, value) in &self.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Error::Transport("a header name is not valid".to_owned()))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| Error::Transport("a header value is not valid".to_owned()))?;
            map.insert(name, value);
        }
        Ok(map)
    }
}

pub trait ExchangeStream: Send {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, Error>>;
}

pub trait ClientSink: Send {
    fn append<'a>(&'a mut self, payload: Vec<u8>) -> BoxFuture<'a, Result<(), Error>>;
}

pub struct ExchangeResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub stream: Box<dyn ExchangeStream>,
}

pub trait Exchange: Send + Sync {
    fn open<'a>(
        &'a self,
        request: ExchangeRequest,
    ) -> BoxFuture<'a, Result<ExchangeResponse, Error>>;
}

pub struct Prepared {
    pub run: PreparedRun,
    headers: Vec<(String, String)>,
    append_headers: Vec<(String, String)>,
    pub origin: String,
    pub client_version: String,
    pub request_id: String,
}

pub fn prepare(
    ctx: &TranslateCtx<'_>,
    body: &[u8],
    authorization: &str,
    ghost_mode: bool,
    origin_hint: Option<&str>,
) -> Result<Prepared, Error> {
    if authorization.trim().is_empty() {
        return Err(Error::Config(
            "no credential was attached for this Cursor provider; its account needs a `bearer` \
             credential before a turn can be opened"
                .to_owned(),
        ));
    }
    let run =
        cursor::prepare_run(ctx, body, &mr_core::ids::new_id()).map_err(|error| match error {
            TranslateError::MalformedRequest { detail, .. } => Error::Request(detail),
            TranslateError::MalformedResponse { detail, .. } => Error::Request(detail),
            other => Error::Request(other.to_string()),
        })?;

    let client_version = resolve_client_version();
    let identity = new_identity()?;
    let headers = cursor::request_headers(authorization, ghost_mode, &client_version, &identity)?;
    let append_headers =
        cursor::append_headers(authorization, ghost_mode, &client_version, &identity)?;

    Ok(Prepared {
        run,
        headers,
        append_headers,
        origin: cursor::backend_origin(origin_hint),
        client_version,
        request_id: identity.request_id,
    })
}

fn resolve_client_version() -> String {
    match std::env::var(cursor::CLIENT_VERSION_ENV) {
        Ok(value) if cursor::is_client_version(&value) => value,
        Ok(_) => {
            tracing::warn!(
                variable = cursor::CLIENT_VERSION_ENV,
                "ignoring a Cursor client version that is not shaped like cli-YYYY.MM.DD-<hex>"
            );
            cursor::PINNED_CLIENT_VERSION.to_owned()
        }
        Err(_) => cursor::PINNED_CLIENT_VERSION.to_owned(),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore as _;
    let mut bytes = [0u8; N];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn new_identity() -> Result<RequestIdentity, Error> {
    let mut uuid = random_bytes::<16>();
    uuid[6] = (uuid[6] & 0x0f) | 0x40;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    let request_id = format!(
        "{}-{}-{}-{}-{}",
        hex(&uuid[0..4]),
        hex(&uuid[4..6]),
        hex(&uuid[6..8]),
        hex(&uuid[8..10]),
        hex(&uuid[10..16])
    );
    let trace = random_bytes::<24>();
    let traceparent = format!("00-{}-{}-01", hex(&trace[0..16]), hex(&trace[16..24]));
    let identity = RequestIdentity {
        request_id,
        traceparent,
    };
    identity
        .validate()
        .map_err(|field| Error::Transport(format!("generated an invalid {field}")))?;
    Ok(identity)
}

enum Verdict {
    Answer,
    Refused {
        status: StatusCode,
        body: Bytes,
    },
}

struct Answers {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    verdict: Option<tokio::sync::oneshot::Sender<Verdict>>,
}

impl Answers {
    fn waiting(&self) -> bool {
        self.verdict.is_some()
    }

    fn decide(&mut self, decision: Verdict) -> bool {
        match self.verdict.take() {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}

fn refusal_body(refusal: &cursor::Refusal, status: StatusCode) -> Bytes {
    let kind = if refusal.model_unavailable {
        "model_unavailable"
    } else if status == StatusCode::BAD_REQUEST {
        "invalid_request_error"
    } else {
        "upstream_error"
    };
    Bytes::from(
        serde_json::json!({
            "error": {
                "type": kind,
                "code": refusal.code,
                "message": refusal.message,
            }
        })
        .to_string(),
    )
}

fn failure_body(message: &str) -> Bytes {
    Bytes::from(
        serde_json::json!({
            "error": {
                "type": "upstream_error",
                "code": "transport_error",
                "message": message,
            }
        })
        .to_string(),
    )
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
}

pub async fn run(
    exchange: Arc<dyn Exchange>,
    prepared: Prepared,
    total_timeout: Duration,
) -> Result<crate::upstream::UpstreamResponse, Error> {
    let started = Instant::now();
    let origin = prepared.origin.clone();

    let request = ExchangeRequest {
        origin: origin.clone(),
        path: cursor::RUN_SSE_PATH,
        headers: prepared.headers.clone(),
        body: Bytes::from(cursor::bidi_request_body(&prepared.request_id)),
    };
    tracing::debug!(
        origin = %request.origin,
        path = request.path,
        bytes = request.body.len(),
        "cursor: opening the turn stream"
    );
    let opened = exchange.open(request).await?;
    tracing::debug!(
        status = opened.status.as_u16(),
        "cursor: the turn stream answered"
    );
    if opened.status != StatusCode::OK {
        let (body, _) = collect(opened.stream, MAX_ERROR_BODY).await?;
        return Ok(crate::upstream::UpstreamResponse {
            status: opened.status,
            headers: opened.headers,
            body: crate::upstream::Body::Complete(body),
            ttfb: started.elapsed(),
            reused_connection: false,
        });
    }

    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let state = StreamState::new(
        prepared.run.model.clone(),
        format!("chatcmpl-{}", hex(&random_bytes::<12>())),
        created,
    )
    .with_tools(prepared.run.tools.clone());
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel::<Verdict>();
    let ttfb = started.elapsed();
    let sink = AppendSink {
        exchange,
        origin,
        request_id: prepared.request_id.clone(),
        headers: prepared.append_headers.clone(),
        seqno: 0,
    };
    tokio::spawn(async move {
        pump(
            opened.stream,
            sink,
            prepared.run.payload,
            state,
            started,
            total_timeout,
            Answers {
                tx,
                verdict: Some(verdict_tx),
            },
        )
        .await;
    });

    if let Ok(Ok(Verdict::Refused { status, body })) =
        tokio::time::timeout(FIRST_ANSWER_GRACE, verdict_rx).await
    {
        tracing::warn!(
            status = status.as_u16(),
            body = %String::from_utf8_lossy(&body),
            "cursor: the turn was refused before it produced an answer; reporting it in place of the stream so the account can be failed over"
        );
        return Ok(crate::upstream::UpstreamResponse {
            status,
            headers: json_headers(),
            body: crate::upstream::Body::Complete(body),
            ttfb: started.elapsed(),
            reused_connection: false,
        });
    }

    Ok(crate::upstream::UpstreamResponse {
        status: StatusCode::OK,
        headers: sse_headers(),
        body: crate::upstream::Body::Channel(crate::upstream::ChannelBody::new(rx)),
        ttfb,
        reused_connection: false,
    })
}

struct AppendSink {
    exchange: Arc<dyn Exchange>,
    origin: String,
    request_id: String,
    headers: Vec<(String, String)>,
    seqno: u32,
}

impl ClientSink for AppendSink {
    fn append<'a>(&'a mut self, payload: Vec<u8>) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let seqno = self.seqno;
            self.seqno = self.seqno.saturating_add(1);
            let body = cursor::bidi_append_request(&self.request_id, seqno, &payload);
            let call = async {
                let opened = self
                    .exchange
                    .open(ExchangeRequest {
                        origin: self.origin.clone(),
                        path: cursor::BIDI_APPEND_PATH,
                        headers: self.headers.clone(),
                        body: Bytes::from(body),
                    })
                    .await?;
                let status = opened.status;
                let (reply, _) = collect(opened.stream, MAX_ERROR_BODY).await?;
                Ok::<_, Error>((status, reply))
            };
            let (status, reply) =
                tokio::time::timeout(APPEND_TIMEOUT, call)
                    .await
                    .map_err(|_| {
                        Error::Transport(format!(
                            "the client message timed out after {}s (append {seqno})",
                            APPEND_TIMEOUT.as_secs()
                        ))
                    })??;
            if status.is_success() {
                tracing::debug!(
                    bytes = payload.len(),
                    seqno,
                    "cursor: the client message was appended"
                );
                return Ok(());
            }
            let detail: String = String::from_utf8_lossy(&reply)
                .trim()
                .chars()
                .take(300)
                .collect();
            Err(Error::Transport(format!(
                "the client message was refused with {} (append {seqno}): {detail}",
                status.as_u16()
            )))
        })
    }
}

fn sse_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    headers
}

async fn collect(
    mut stream: Box<dyn ExchangeStream>,
    cap: usize,
) -> Result<(Bytes, Duration), Error> {
    let started = Instant::now();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next_chunk().await? {
        let room = cap.saturating_sub(out.len());
        if room == 0 {
            break;
        }
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok((Bytes::from(out), started.elapsed()))
}

async fn pump(
    mut stream: Box<dyn ExchangeStream>,
    mut sink: AppendSink,
    first: Vec<u8>,
    mut state: StreamState,
    started: Instant,
    total_timeout: Duration,
    mut answers: Answers,
) {
    tracing::debug!(bytes = first.len(), "cursor: appending the run request");
    if let Err(error) = sink.append(first).await {
        let message = error.to_string();
        failed_before_answer(&mut state, &mut sink, &mut answers, &message).await;
        return;
    }
    let deadline = started + total_timeout;
    let mut decoder = FrameDecoder::new();
    let mut grace: Option<Instant> = None;
    'turn: loop {
        if answers.tx.is_closed() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            let effects = state.on_timeout();
            flush(&mut sink, effects, &answers.tx).await;
            break;
        }
        let read_by = grace.map_or(deadline, |at| at.min(deadline));
        let read_by = tokio::time::Instant::from_std(read_by);
        match tokio::time::timeout_at(read_by, stream.next_chunk()).await {
            Err(_) => {
                let effects = match grace {
                    Some(at) if at < deadline => state.on_kv_grace_expired(),
                    _ => state.on_timeout(),
                };
                flush(&mut sink, effects, &answers.tx).await;
                break;
            }
            Ok(Ok(None)) => {
                if answers.waiting() && !state.has_text() {
                    let body = failure_body("the turn ended before it produced an answer");
                    if answers.decide(Verdict::Refused {
                        status: StatusCode::BAD_GATEWAY,
                        body,
                    }) {
                        break;
                    }
                }
                let effects = state.on_server_end();
                flush(&mut sink, effects, &answers.tx).await;
                break;
            }
            Ok(Err(error)) => {
                let message = error.to_string();
                failed_before_answer(&mut state, &mut sink, &mut answers, &message).await;
                break;
            }
            Ok(Ok(Some(chunk))) => {
                tracing::trace!(
                    bytes = chunk.len(),
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "cursor: the server sent bytes"
                );
                let frames = match decoder.push(&chunk) {
                    Ok(frames) => frames,
                    Err(error) => {
                        let message = error.to_string();
                        failed_before_answer(&mut state, &mut sink, &mut answers, &message).await;
                        break;
                    }
                };
                for frame in frames {
                    tracing::trace!(
                        bytes = frame.payload.len(),
                        trailer = frame.trailer,
                        tag = frame.payload.first().copied().unwrap_or(0),
                        "cursor: frame decoded"
                    );
                    if answers.waiting() && !state.has_text() {
                        if let Some(refusal) = cursor::refusal(&frame) {
                            let status = StatusCode::from_u16(refusal.status())
                                .unwrap_or(StatusCode::BAD_GATEWAY);
                            let body = refusal_body(&refusal, status);
                            if answers.decide(Verdict::Refused { status, body }) {
                                break 'turn;
                            }
                        }
                    }
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let effects = match state.on_frame(&frame, elapsed_ms) {
                        Ok(effects) => effects,
                        Err(error) => {
                            let message = error.to_string();
                            failed_before_answer(&mut state, &mut sink, &mut answers, &message)
                                .await;
                            break 'turn;
                        }
                    };
                    let next_grace = effects.kv_grace_deadline_ms;
                    let ended = effects.ended;
                    if !effects.sse.is_empty() {
                        answers.decide(Verdict::Answer);
                    }
                    flush(&mut sink, effects, &answers.tx).await;
                    if ended {
                        break 'turn;
                    }
                    if let Some(ms) = next_grace {
                        grace = Some(started + Duration::from_millis(ms));
                    }
                }
            }
        }
    }

    if let Err(error) = decoder.finish() {
        let message = error.to_string();
        failed_before_answer(&mut state, &mut sink, &mut answers, &message).await;
    }
}

async fn failed_before_answer(
    state: &mut StreamState,
    sink: &mut AppendSink,
    answers: &mut Answers,
    message: &str,
) {
    let refused = Verdict::Refused {
        status: StatusCode::BAD_GATEWAY,
        body: failure_body(message),
    };
    if answers.decide(refused) {
        return;
    }
    let effects = state.on_transport_error(message);
    flush(sink, effects, &answers.tx).await;
}

async fn flush(
    sink: &mut dyn ClientSink,
    effects: cursor::Effects,
    tx: &tokio::sync::mpsc::Sender<Bytes>,
) {
    for payload in effects.outbound {
        if sink.append(payload).await.is_err() {
            return;
        }
    }
    if !effects.sse.is_empty() && tx.send(Bytes::from(effects.sse)).await.is_err() {
    }
}

pub struct DirectH2Exchange {
    tls: tokio_rustls::TlsConnector,
}

impl DirectH2Exchange {
    pub fn new() -> Result<Self, Error> {
        static CONFIG: OnceLock<Result<std::sync::Arc<rustls::ClientConfig>, String>> =
            OnceLock::new();
        let config = CONFIG.get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let mut config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"h2".to_vec()];
            config.resumption = rustls::client::Resumption::in_memory_sessions(256);
            Ok(std::sync::Arc::new(config))
        });
        match config {
            Ok(config) => Ok(Self {
                tls: tokio_rustls::TlsConnector::from(std::sync::Arc::clone(config)),
            }),
            Err(message) => Err(Error::Config(message.clone())),
        }
    }
}

pub fn default_exchange() -> Result<Arc<dyn Exchange>, Error> {
    static EXCHANGE: OnceLock<Result<Arc<DirectH2Exchange>, String>> = OnceLock::new();
    let built = EXCHANGE.get_or_init(|| {
        DirectH2Exchange::new()
            .map(Arc::new)
            .map_err(|error| error.to_string())
    });
    match built {
        Ok(exchange) => Ok(Arc::clone(exchange) as Arc<dyn Exchange>),
        Err(message) => Err(Error::Config(message.clone())),
    }
}

struct H2Stream {
    _send: h2::SendStream<Bytes>,
    recv: h2::RecvStream,
}

impl ExchangeStream for H2Stream {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, Error>> {
        Box::pin(async move {
            match futures_util::future::poll_fn(|cx| self.recv.poll_data(cx)).await {
                None => Ok(None),
                Some(Err(error)) => Err(Error::Transport(error.to_string())),
                Some(Ok(data)) => {
                    let len = data.len();
                    let _ = self.recv.flow_control().release_capacity(len);
                    Ok(Some(data))
                }
            }
        })
    }
}

impl Exchange for DirectH2Exchange {
    fn open<'a>(
        &'a self,
        request: ExchangeRequest,
    ) -> BoxFuture<'a, Result<ExchangeResponse, Error>> {
        Box::pin(async move {
            match tokio::time::timeout(OPEN_TIMEOUT, self.open_stream(request)).await {
                Ok(opened) => opened,
                Err(_) => Err(Error::Transport(format!(
                    "opening the stream timed out after {}s",
                    OPEN_TIMEOUT.as_secs()
                ))),
            }
        })
    }
}

impl DirectH2Exchange {
    async fn open_stream(&self, request: ExchangeRequest) -> Result<ExchangeResponse, Error> {
        {
            let authority = request.origin.clone();
            let (host, port) = split_origin(&authority)?;
            let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|error| Error::Transport(format!("connect to {authority}: {error}")))?;
            let _ = tcp.set_nodelay(true);
            let server_name =
                rustls::pki_types::ServerName::try_from(host.clone()).map_err(|_| {
                    Error::Transport("the host is not a valid TLS server name".to_owned())
                })?;
            let tls = self
                .tls
                .connect(server_name, tcp)
                .await
                .map_err(|error| Error::Transport(format!("tls to {authority}: {error}")))?;

            let (send_request, connection) = h2::client::handshake(tls)
                .await
                .map_err(|error| Error::Transport(format!("h2 handshake: {error}")))?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    tracing::debug!(%error, "cursor h2 connection ended");
                }
            });
            let mut send_request = send_request;

            let mut http_request = http::Request::builder()
                .method(http::Method::POST)
                .uri(request_uri(&request.origin, request.path)?)
                .version(http::Version::HTTP_2)
                .body(())
                .map_err(|error| Error::Transport(error.to_string()))?;
            *http_request.headers_mut() = request.header_map()?;

            let empty = request.body.is_empty();
            let (response, mut send) = send_request
                .send_request(http_request, empty)
                .map_err(|error| Error::Transport(error.to_string()))?;
            if !empty {
                let bytes = request.body.len();
                send.send_data(request.body, true).map_err(|error| {
                    Error::Transport(format!("request body ({bytes} bytes): {error}"))
                })?;
            }
            let response = response
                .await
                .map_err(|error| Error::Transport(format!("response head: {error}")))?;
            let (head, recv) = response.into_parts();
            Ok(ExchangeResponse {
                status: head.status,
                headers: head.headers,
                stream: Box::new(H2Stream { _send: send, recv }),
            })
        }
    }
}

fn request_uri(origin: &str, path: &str) -> Result<http::Uri, Error> {
    let uri: http::Uri = format!("{}{}", origin.trim_end_matches('/'), path)
        .parse()
        .map_err(|error| {
            Error::Config(format!("a Cursor request URI could not be built: {error}"))
        })?;
    if uri.scheme_str() != Some("https") || uri.authority().is_none() {
        return Err(Error::Config(
            "a Cursor request URI needs an https scheme and an authority".to_owned(),
        ));
    }
    Ok(uri)
}

fn split_origin(origin: &str) -> Result<(String, u16), Error> {
    let rest = origin
        .strip_prefix("https://")
        .ok_or_else(|| Error::Config("a Cursor origin must be https".to_owned()))?;
    let rest = rest.trim_end_matches('/');
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => (
            host.to_owned(),
            port.parse::<u16>().map_err(|_| {
                Error::Config("the Cursor origin's port is not a number".to_owned())
            })?,
        ),
        _ => (rest.to_owned(), 443),
    };
    if host.is_empty() {
        return Err(Error::Config("the Cursor origin has no host".to_owned()));
    }
    Ok((host, port))
}
