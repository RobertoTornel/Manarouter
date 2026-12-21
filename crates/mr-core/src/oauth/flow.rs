//! Loopback redirects, device-code pacing, and the HTTPS client every platform's token calls
//! use.
//!
//! Three separations this file exists to keep:
//!
//! * **State machine vs I/O.** [`DeviceSchedule`] and [`PollPlan`] decide *when* the next poll
//!   may go out and *when* the flow is over; [`drive_device_polls`] performs the sleeping and
//!   the network calls. The schedule is testable with no sockets at all.
//! * **Bind vs publish.** The redirect URI is always derived from the port that was actually
//!   bound ([`Loopback::redirect_uri`]), never from a constant: publishing `…:1455/…` while the
//!   fallback bound 1457 would send the browser to a dead port.
//! * **One callback, bounded in time.** The listener accepts until one *matching-path* request
//!   arrives or the deadline passes, verifies `state` in constant time, renders a
//!   self-contained HTML page and never echoes the code back to the browser.

use std::io;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri};
use http_body_util::{BodyExt as _, Full};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::rt::TokioExecutor;
use rand::rngs::OsRng;
use rand::RngCore as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::{oauth_error, DeviceAuthorization, DevicePoll, OAuthPlatform, RedirectPorts};
use crate::error::{Error, Result};

/// Upper bound on a single token-endpoint exchange or refresh.
///
/// Long enough for a slow TLS handshake, short enough that a hung provider surfaces as an error
/// the refresher can classify instead of pinning a single-flight slot forever.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Percent-encode one query or form component.
///
/// Everything outside RFC 3986's unreserved set (`A-Za-z0-9-._~`) is escaped, so a code, state
/// or scope string with `&`, `=`, `+` or a non-ASCII byte cannot alter the structure of the
/// message it travels in. The `+` case is the classic trap: form encoding reads a raw `+` as a
/// space, so leaving it unescaped corrupts any value that legitimately contains one.
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Decode one query or form component: `%XX` escapes, plus `+` as a space (form convention).
///
/// Invalid escapes are left verbatim rather than failing: a malformed value will be rejected
/// downstream (state comparison, code exchange) where the error can be reported properly.
pub fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                // Decode from bytes, never by slicing the &str: the next two bytes may fall
                // inside a multi-byte character (e.g. "%aé"), and slicing there panics.
                fn hex_digit(b: u8) -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                }
                match (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi << 4) | lo);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A fresh OAuth `state`: 32 CSPRNG bytes, base64url without padding (43 chars).
///
/// The state is the CSRF token of the redirect flow: it is minted before the browser opens,
/// comes back on the callback, and must match before the code is accepted. Randomness matters —
/// a guessable state lets an attacker who can hit the loopback port pre-author a callback.
pub fn new_state() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Compare the returned `state` against the one we issued, **in constant time**.
///
/// # Why constant time (CSRF)
///
/// The state is a single-use secret gate: if an attacker can drive a victim's browser to
/// `http://127.0.0.1:port/auth/callback?code=<theirs>&state=<guess>`, a *byte-by-byte* comparison
/// that returns early on the first mismatch leaks the longest correct prefix through timing —
/// the attacker refines the guess one response-time measurement per character and eventually
/// forges a callback that our own listener accepts, exchanging a code we never authorized. The
/// XOR fold below touches every byte regardless of where a difference sits, so the response time
/// carries no information about the expected state. The length check that runs first is safe to
/// short-circuit: the length is fixed by our own minting (43 chars) and is not a secret — the
/// content is.
pub fn state_matches(expected: &str, received: &str) -> bool {
    if expected.len() != received.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(received.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Build an `application/x-www-form-urlencoded` body from ordered pairs.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The reply of one token-endpoint call, before any platform interprets it.
#[derive(Debug, Clone)]
pub struct HttpReply {
    /// HTTP status — classification of a refresh failure starts here.
    pub status: u16,
    /// Body, lossily decoded: error bodies from token endpoints are human-readable text or
    /// JSON, never binary.
    pub body: String,
    /// `Content-Type`, so a platform can choose JSON vs form decoding (GitHub's device
    /// endpoints answer either).
    pub content_type: Option<String>,
    /// All response headers, lowercased names, first value wins. Freecode reads its
    /// `Date` and `x-freecode-server-time` headers to align refresh timing with the server.
    pub headers: Vec<(String, String)>,
    /// Whether the transport followed a redirect before producing this reply.
    ///
    /// The plain [`Http`] client never follows redirects, so it always reports `false` and a
    /// `3xx` reaches the platform as a non-success status — which is exactly the
    /// `rejectRedirects` behaviour Freecode's token and session calls rely on. The
    /// impersonated client does follow them, so it reports the truth and a platform that must
    /// not accept a redirected reply can check this flag.
    pub redirected: bool,
}

impl HttpReply {
    /// One response header by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

type HttpsClient = LegacyClient<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// A small HTTPS client shared by every platform's token calls.
///
/// Construction mirrors `manarouter-relay/src/upstream.rs`: webpki roots (no system store
/// dependency), ALPN `h2` then `http/1.1`, Nagle off. OAuth calls are rare (login, refresh),
/// so the pool is deliberately tiny.
pub struct Http {
    client: HttpsClient,
}

/// Transport seam used by OAuth protocols and deterministic unit tests.
#[async_trait::async_trait]
pub trait OAuthHttp: Send + Sync {
    async fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
    ) -> Result<HttpReply>;
    async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<HttpReply>;
    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply>;
    async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply>;
    /// `GET` with a caller-supplied deadline (server-time probes use a short one).
    async fn get_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpReply> {
        self.get(url, headers).await
    }
    /// `HEAD` with a caller-supplied deadline.
    async fn head_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpReply> {
        self.head(url, headers).await
    }
    /// Form `POST` with a caller-supplied deadline (refresh grants use the long one).
    async fn post_form_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpReply> {
        self.post_form(url, headers, pairs).await
    }
    /// JSON `POST` with a caller-supplied deadline.
    async fn post_json_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
        _timeout: Duration,
    ) -> Result<HttpReply> {
        self.post_json(url, headers, body).await
    }
}

#[async_trait::async_trait]
impl OAuthHttp for Http {
    async fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
    ) -> Result<HttpReply> {
        Http::post_form(self, url, headers, pairs).await
    }
    async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<HttpReply> {
        Http::post_json(self, url, headers, body).await
    }
    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        Http::get(self, url, headers).await
    }
    async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        Http::head(self, url, headers).await
    }
    async fn get_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        Http::send(self, Method::GET, url, None, None, headers, timeout, None).await
    }
    async fn head_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        Http::send(self, Method::HEAD, url, None, None, headers, timeout, None).await
    }
    async fn post_form_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        let body = form_body(pairs);
        Http::send(
            self,
            Method::POST,
            url,
            Some("application/x-www-form-urlencoded"),
            Some(body),
            headers,
            timeout,
            None,
        )
        .await
    }
    async fn post_json_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
        timeout: Duration,
    ) -> Result<HttpReply> {
        Http::send(
            self,
            Method::POST,
            url,
            Some("application/json"),
            Some(body),
            headers,
            timeout,
            None,
        )
        .await
    }
}

impl Http {
    /// Build the client. The webpki roots are loaded once per process — they never change.
    pub fn new() -> Result<Self> {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let mut tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let mut http = HttpConnector::new();
        http.set_nodelay(true);
        http.enforce_http(false);

        let https = HttpsConnector::from((http, std::sync::Arc::new(tls)));
        let client = LegacyClient::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .http2_only(false)
            .build(https);
        Ok(Self { client })
    }

    /// The process-wide instance, built on first use.
    pub fn shared() -> Result<&'static Http> {
        static HTTP: std::sync::OnceLock<Http> = std::sync::OnceLock::new();
        if let Some(existing) = HTTP.get() {
            return Ok(existing);
        }
        let built = Self::new()?;
        Ok(HTTP.get_or_init(|| built))
    }

    /// `POST` an `application/x-www-form-urlencoded` body — the encoding Google, OpenAI's
    /// authorization-code grant and GitHub's device endpoint all use.
    pub async fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/x-www-form-urlencoded"),
            Some(form_body(pairs)),
            headers,
            REQUEST_TIMEOUT,
            Some(1024 * 1024),
        )
        .await
    }

    /// `POST` a JSON body — the encoding OpenAI's *refresh* grant uses on the very same
    /// endpoint its exchange grant posts as form (see `codex.rs`).
    pub async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/json"),
            Some(body),
            headers,
            REQUEST_TIMEOUT,
            Some(1024 * 1024),
        )
        .await
    }

    /// Plain `GET`, for identity endpoints.
    pub async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        self.send(
            Method::GET,
            url,
            None,
            None,
            headers,
            REQUEST_TIMEOUT,
            Some(1024 * 1024),
        )
        .await
    }

    /// Plain `HEAD`, for server-time probes.
    pub async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        self.send(
            Method::HEAD,
            url,
            None,
            None,
            headers,
            REQUEST_TIMEOUT,
            Some(1024 * 1024),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        method: Method,
        url: &str,
        content_type: Option<&str>,
        body: Option<String>,
        headers: &[(&str, &str)],
        timeout: Duration,
        max_reply: Option<usize>,
    ) -> Result<HttpReply> {
        // Query strings are never logged or echoed in errors: a URL can always end up carrying
        // something sensitive, and the host is what an operator needs to diagnose a failure.
        let uri: Uri = url
            .parse()
            .map_err(|_| oauth_error(format!("invalid {method} url for OAuth")))?;
        let host = uri.host().unwrap_or("<no host>").to_string();

        // Build the header map explicitly so a platform-supplied `User-Agent` or
        // `Content-Type` replaces the default instead of being appended as a duplicate.
        let mut map = HeaderMap::new();
        map.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("manarouter-oauth/1.0"),
        );
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| oauth_error(format!("invalid OAuth header name for {host}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| oauth_error(format!("invalid OAuth header value for {host}")))?;
            map.insert(name, value);
        }
        if let Some(content_type) = content_type {
            map.insert(
                CONTENT_TYPE,
                HeaderValue::from_str(content_type)
                    .map_err(|_| oauth_error(format!("invalid content type for {host}")))?,
            );
        }
        let mut builder = hyper::Request::builder().method(method).uri(uri);
        if let Some(target) = builder.headers_mut() {
            *target = map;
        }
        let request = builder
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|e| oauth_error(format!("building OAuth request for {host}: {e}")))?;

        let response = tokio::time::timeout(timeout, self.client.request(request))
            .await
            .map_err(|_| oauth_error(format!("timed out contacting {host}")))?
            .map_err(|e| Error::Io(io::Error::other(format!("OAuth request to {host}: {e}"))))?;

        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        // Bound the reply: a bare `collect()` under a timeout lets a hostile or broken
        // token endpoint stream gigabytes into RAM before the deadline fires. Token replies
        // are a few kilobytes; one mebibyte is well above any legitimate error body.
        let max_reply = max_reply.unwrap_or(1024 * 1024);
        let reply = http_body_util::Limited::new(response.into_body(), max_reply);
        let collected = tokio::time::timeout(timeout, reply.collect())
            .await
            .map_err(|_| oauth_error(format!("timed out reading the reply from {host}")))?
            .map_err(|e| Error::Io(io::Error::other(format!("OAuth reply from {host}: {e}"))))?
            .to_bytes();

        Ok(HttpReply {
            status,
            body: String::from_utf8_lossy(&collected).into_owned(),
            content_type,
            headers,
            redirected: false,
        })
    }
}

/// A browser-impersonated HTTPS client for token calls on Cloudflare-guarded platforms.
///
/// Mistral Vibe's Ory endpoint (`auth.mistral.ai`) is fronted by Cloudflare: the plain rustls
/// client above is answered with `403 error 1010` (browser integrity challenge), while the
/// desktop app's Chrome fingerprint is accepted. This client presents the same Chrome 124 TLS
/// and HTTP/2 fingerprint the relay's browser-emulated upstream transport uses, and implements
/// [`OAuthHttp`] so the Vibe token exchange and refresh can use it.
#[derive(Clone)]
pub struct ImpersonatingHttp {
    client: rquest::Client,
}

impl ImpersonatingHttp {
    /// Build the Chrome-impersonated client. Fails only if the emulated client cannot be built.
    pub fn new() -> Result<Self> {
        let client = rquest::Client::builder()
            .emulation(rquest_util::Emulation::Chrome124)
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| oauth_error(format!("building the impersonating OAuth client: {e}")))?;
        Ok(Self { client })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        method: Method,
        url: &str,
        content_type: Option<&str>,
        body: Option<String>,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        let host = url
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("<no host>")
            .to_string();
        let mut builder = self.client.request(method.clone(), url);
        // The default Content-Type goes down first so a platform-supplied one replaces it
        // rather than being appended as a duplicate.
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder = builder.body(body.unwrap_or_default());
        let response = tokio::time::timeout(timeout, builder.send())
            .await
            .map_err(|_| oauth_error(format!("timed out contacting {host}")))?
            .map_err(|e| Error::Io(io::Error::other(format!("OAuth request to {host}: {e}"))))?;
        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let redirected = response.url().as_str().trim_end_matches('/') != url.trim_end_matches('/');
        const MAX_REPLY: usize = 1024 * 1024;
        let reply = http_body_util::Limited::new(rquest::Body::from(response), MAX_REPLY);
        let body = tokio::time::timeout(timeout, reply.collect())
            .await
            .map_err(|_| oauth_error(format!("timed out reading the reply from {host}")))?
            .map_err(|e| Error::Io(io::Error::other(format!("OAuth reply from {host}: {e}"))))?
            .to_bytes();
        Ok(HttpReply {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
            content_type,
            headers,
            redirected,
        })
    }
}

#[async_trait::async_trait]
impl OAuthHttp for ImpersonatingHttp {
    async fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/x-www-form-urlencoded"),
            Some(form_body(pairs)),
            headers,
            REQUEST_TIMEOUT,
        )
        .await
    }
    async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/json"),
            Some(body),
            headers,
            REQUEST_TIMEOUT,
        )
        .await
    }
    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        self.send(Method::GET, url, None, None, headers, REQUEST_TIMEOUT)
            .await
    }
    async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
        self.send(Method::HEAD, url, None, None, headers, REQUEST_TIMEOUT)
            .await
    }
    async fn get_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        self.send(Method::GET, url, None, None, headers, timeout)
            .await
    }
    async fn head_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        self.send(Method::HEAD, url, None, None, headers, timeout)
            .await
    }
    async fn post_form_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pairs: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/x-www-form-urlencoded"),
            Some(form_body(pairs)),
            headers,
            timeout,
        )
        .await
    }
    async fn post_json_with_timeout(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
        timeout: Duration,
    ) -> Result<HttpReply> {
        self.send(
            Method::POST,
            url,
            Some("application/json"),
            Some(body),
            headers,
            timeout,
        )
        .await
    }
}

/// One delivered browser callback, after `state` verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Callback {
    /// The authorization code — to be exchanged, never logged or rendered.
    pub code: String,
    /// The state that was verified (already matched; kept for tests and logs-of-shape).
    pub state: String,
    /// The port the listener actually bound.
    pub port: u16,
}

/// Escape text for embedding in HTML.
///
/// The failure page shows the provider's `error`/`error_description` parameters, which are
/// attacker-influenced input on a loopback URL: unescaped, `&error=<script>…` would run in a
/// page we serve. Keep this conservative — the pages take no scripts either way.
pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Control bytes have no business in a rendered message and can break the page.
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

const PAGE_STYLE: &str = "body{font-family:system-ui,sans-serif;margin:4rem auto;max-width:32rem;\
color:#111;background:#fafafa}h1{font-size:1.4rem}code{background:#eee;padding:.1rem .3rem;\
border-radius:.25rem}";

/// The page shown after a successful login. Self-contained: no scripts, no external requests —
/// this window is only ever shown to confirm, then closed by the human.
pub fn success_page(label: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Sign-in complete</title><style>{PAGE_STYLE}</style></head><body>\
         <h1>Sign-in complete</h1><p>{}</p>\
         <p>You can close this window and return to the terminal.</p></body></html>",
        escape_html(label)
    )
}

/// The page shown when the callback is refused. The reason is escaped; the code and state are
/// never echoed — they would end up in browser history and in any screenshot of the failure.
pub fn failure_page(reason: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Sign-in failed</title><style>{PAGE_STYLE}</style></head><body>\
         <h1>Sign-in failed</h1><p>{}</p>\
         <p>You can close this window and try again from the terminal.</p></body></html>",
        escape_html(reason)
    )
}

/// Split `GET /path?a=1&b=2 HTTP/1.1` into `(method, target)`.
///
/// Pure, so the parser is testable without a socket. A missing or non-HTTP version is refused
/// rather than guessed at: a request line we do not fully recognise gets a 400 from the caller,
/// not best-effort parsing of a shape we have not seen before.
pub fn parse_request_line(head: &str) -> Option<(&str, &str)> {
    let mut parts = head.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    Some((method, target))
}

/// Query string → pairs, percent-decoding both sides.
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(part), String::new()),
        })
        .collect()
}

/// An authorization code recovered from text the operator pasted, rather than from the socket.
///
/// The state travels separately because the caller must still compare it against the session's
/// own state. A pasted URL is attacker-influenced input exactly like a loopback request: skipping
/// that comparison would turn "paste your redirect" into a way to redeem a code from somebody
/// else's flow.
pub struct PastedRedirect {
    /// The code to exchange. Never logged; `Debug` reports its length only.
    pub code: String,
    /// The `state` the provider echoed back, if the pasted text carried one.
    pub state: Option<String>,
}

impl std::fmt::Debug for PastedRedirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PastedRedirect")
            .field("code", &format_args!("<{} bytes>", self.code.len()))
            .field("state_present", &self.state.is_some())
            .finish()
    }
}

/// Recover the authorization code from a redirect the operator pasted by hand.
///
/// This is the fallback for a loopback redirect that never arrived — the browser is on another
/// machine, the port was taken, or the tab was closed. The operator is looking at an address bar
/// that failed to load, so the input may be the whole URL, the query string alone, or just the
/// code value; all three are accepted, because the difference between them is an accident of what
/// they selected, not a different intent.
///
/// Recover a redirect using the conventional URL, query, and code#state forms.
pub fn parse_pasted_redirect(pasted: &str) -> Result<PastedRedirect, String> {
    parse_pasted_redirect_inner(pasted)
}

/// Antigravity's local IDE flow uses a provider-displayed, unpredictable code. Hand nonempty
/// pastes directly to token exchange rather than guessing whether the value looks like a URL.
pub fn parse_antigravity_paste(pasted: &str) -> Result<PastedRedirect, String> {
    if pasted.trim().is_empty() {
        return Err("paste the code the provider displayed".into());
    }
    // Antigravity codes are random provider-generated values. Do not infer their format: pass
    // exactly what was pasted to the token exchange, which validates the code and PKCE binding.
    Ok(PastedRedirect {
        code: pasted.to_owned(),
        state: None,
    })
}

fn parse_pasted_redirect_inner(pasted: &str) -> Result<PastedRedirect, String> {
    // A redirect URL is short. Anything longer is not one, and parsing arbitrary input as if it
    // were is how a paste box becomes a denial-of-service.
    const LIMIT: usize = 8 * 1024;

    let trimmed = pasted.trim();
    if trimmed.is_empty() {
        return Err("paste the URL the browser was redirected to, or its code parameter".into());
    }
    if trimmed.len() > LIMIT {
        return Err("that is too long to be a redirect URL".into());
    }

    if trimmed.chars().any(char::is_control) {
        return Err("the pasted value contains control characters".into());
    }

    // Strip scheme and path: keep the query when there is one, otherwise treat the whole value as
    // either a bare query or a bare code.
    let query = trimmed
        .split_once('?')
        .map(|(_, rest)| rest.split('#').next().unwrap_or(rest))
        .unwrap_or(trimmed);

    if !query.contains('=') {
        if trimmed.contains("://") || trimmed.starts_with('/') {
            return Err("that URL carries no authorization code: the sign-in probably did not finish; copy the callback URL".into());
        }
        if let Some((code, state)) = trimmed.split_once('#') {
            if !code.is_empty() && !state.is_empty() {
                return Ok(PastedRedirect {
                    code: code.to_owned(),
                    state: Some(state.to_owned()),
                });
            }
        }
        return Ok(PastedRedirect {
            code: trimmed.to_owned(),
            state: None,
        });
    }
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut description = None;
    for (key, value) in parse_query(query) {
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            "error_description" => description = Some(value),
            _ => {}
        }
    }
    if let Some(error) = error {
        return Err(match description {
            Some(description) if !description.is_empty() => {
                format!("the provider refused the sign-in: {error} ({description})")
            }
            _ => format!("the provider refused the sign-in: {error}"),
        });
    }
    let code = code
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "the pasted URL has a query but no code parameter".to_string())?;
    Ok(PastedRedirect { code, state })
}

/// Cap provider-supplied text that will be rendered: 200 characters, on a `char` boundary so
/// multi-byte input cannot panic the truncation.
fn clip(value: &str) -> String {
    const LIMIT: usize = 200;
    if value.chars().count() <= LIMIT {
        return value.to_string();
    }
    let mut out: String = value.chars().take(LIMIT).collect();
    out.push('…');
    out
}

/// A bound loopback listener waiting for the browser to come back.
#[derive(Debug)]
pub struct Loopback {
    listener: TcpListener,
    redirects: RedirectPorts,
    port: u16,
}

/// Bind a loopback-only listener for the redirect.
///
/// This deliberately does **not** use a dual-stack socket bound to `::`. `::` is the unspecified
/// address — every interface — so the browser callback would be reachable from the LAN: any other
/// host could POST a bogus `?error=` and abort the operator's login, and the plaintext redirect
/// would leave the machine. The capture is a loopback seam, so it is bound as one: `127.0.0.1`
/// first (which every browser reaches for `localhost`), then `::1` for IPv6-only stacks.
async fn bind_loopback(port: u16) -> io::Result<TcpListener> {
    match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
        Ok(listener) => Ok(listener),
        // Only for the name `localhost`: the browser may resolve it to either loopback family,
        // so listening on ::1 still catches the callback. For a literal address there is no such
        // choice — the redirect names one address, and listening on the other would never receive
        // the request.
        Err(ipv4_error) => TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port))
            .await
            .map_err(|_| ipv4_error),
    }
}

impl Loopback {
    /// Bind the platform's redirect ports **in order**, first one that accepts wins.
    ///
    /// The socket family follows the registered redirect host. For `localhost`, IPv6 loopback
    /// is preferred (with IPv4 fallback), matching browsers that resolve localhost to `::1`.
    ///
    /// `validate_port` is the platform's [`OAuthPlatform::validates_redirect_port`] contract:
    /// refuse to publish a redirect for anything outside the declared set (an ephemeral port
    /// reaching a platform that promised a registered one is a bug, not a convenience).
    pub async fn bind(redirects: RedirectPorts, validate_port: bool) -> Result<Self> {
        let candidates = redirects.candidates();
        let mut failures: Vec<String> = Vec::new();
        for port in candidates.clone() {
            // The registered redirect host is `localhost` for some platforms and `127.0.0.1` for
            // others; both resolve to loopback, and both are bound as loopback here. A wide bind
            // would expose the capture to the LAN.
            let bind_result = match redirects.host {
                "localhost" => bind_loopback(port).await,
                _ => TcpListener::bind((redirects.host, port)).await,
            };
            match bind_result {
                Ok(listener) => {
                    let actual = listener
                        .local_addr()
                        .map_err(|e| oauth_error(format!("bound socket has no address: {e}")))?
                        .port();
                    if validate_port && !candidates.contains(&actual) {
                        return Err(oauth_error(format!("loopback bound port {actual} is outside the platform's declared redirect set {candidates:?}")));
                    }
                    return Ok(Self {
                        listener,
                        redirects,
                        port: actual,
                    });
                }
                Err(e) => failures.push(format!("port {port}: {e}")),
            }
        }
        Err(oauth_error(format!(
            "could not bind any loopback redirect port ({})",
            failures.join("; ")
        )))
    }

    /// The actual bound port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The redirect URI for **this** bind — built after the port is known, never from a
    /// constant, so the URL given to the browser can only point at a live listener.
    pub fn redirect_uri(&self) -> String {
        self.redirects.redirect_uri(self.port)
    }

    /// Serve until one callback arrives on the redirect path, then verify it.
    ///
    /// Requests on other paths get a 404 page and the listener keeps waiting — browsers fetch
    /// `/favicon.ico` eagerly, and letting that consume the single callback would strand every
    /// login. `state` is checked in constant time ([`state_matches`]); a request with a wrong or
    /// missing state is answered and ignored, and the listener keeps waiting. Bounded by `timeout` end to end, including the accept loop.
    pub async fn await_callback(
        self,
        expected_state: &str,
        label: &str,
        timeout: Duration,
    ) -> Result<Callback> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                return Err(oauth_error(
                    "timed out waiting for the browser to return to the loopback redirect",
                ));
            };
            if remaining.is_zero() {
                return Err(oauth_error(
                    "timed out waiting for the browser to return to the loopback redirect",
                ));
            }

            let accepted = tokio::time::timeout(remaining, self.listener.accept()).await;
            let (mut socket, _) = match accepted {
                Err(_) => {
                    return Err(oauth_error(
                        "timed out waiting for the browser to return to the loopback redirect",
                    ))
                }
                Ok(Err(e)) => return Err(Error::Io(e)),
                Ok(Ok(pair)) => pair,
            };

            // Read the request head under a short per-connection deadline: browsers open idle
            // speculative connections to loopback, and one that never sends a byte must not
            // starve the real callback queued behind it for the whole login window.
            let conn_deadline = deadline.min(tokio::time::Instant::now() + HEAD_READ_LIMIT);
            let mut head = Vec::with_capacity(1024);
            let mut chunk = [0u8; 1024];
            let head_result: Result<Vec<u8>> = async {
                loop {
                    let left = conn_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        return Err(oauth_error("timed out reading the browser callback"));
                    }
                    let read = tokio::time::timeout(left, socket.read(&mut chunk)).await;
                    let n = match read {
                        Err(_) => {
                            return Err(oauth_error("timed out reading the browser callback"))
                        }
                        Ok(Err(e)) => return Err(Error::Io(e)),
                        Ok(Ok(n)) => n,
                    };
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&chunk[..n]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") || head.len() > 8 * 1024 {
                        break;
                    }
                }
                Ok(head)
            }
            .await;

            let head = match head_result {
                Ok(bytes) => bytes,
                Err(_) => continue, // stalled or reset client: keep accepting
            };
            let head_text = String::from_utf8_lossy(&head).into_owned();
            let Some((method, target)) = parse_request_line(&head_text) else {
                write_page(
                    &mut socket,
                    "400 Bad Request",
                    &failure_page("Malformed request."),
                )
                .await;
                continue;
            };
            if !method.eq_ignore_ascii_case("GET") {
                write_page(
                    &mut socket,
                    "405 Method Not Allowed",
                    &failure_page("Expected GET."),
                )
                .await;
                continue;
            }

            let (path, query) = match target.split_once('?') {
                Some((p, q)) => (p, q),
                None => (target, ""),
            };
            if path != self.redirects.path {
                write_page(&mut socket, "404 Not Found", &failure_page("Unknown path.")).await;
                continue;
            }

            let params = parse_query(query);

            // Anything that reaches this port is untrusted: any web page the operator has open
            // can fire a blind GET at a loopback URL. Only a request carrying the right `state`
            // may end the login, whether it reports a code or a provider refusal; everything else
            // gets a page and the listener keeps waiting, so a stray request cannot abort a
            // login the human is still completing.
            let code = params
                .iter()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.clone());
            let returned_state = params
                .iter()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.clone());

            let Some(returned_state) = returned_state.filter(|s| state_matches(expected_state, s))
            else {
                // Discard the code: accepting it would make the CSRF gate decorative. The page
                // explains the gate rather than saying "mismatch".
                write_page(
                    &mut socket,
                    "200 OK",
                    &failure_page(
                        "State check failed. This login was started somewhere else or has \
                         already been used; nothing was exchanged. If you are signing in, \
                         finish in the browser tab the sign-in opened.",
                    ),
                )
                .await;
                continue;
            };

            // Provider-reported denial arrives as `?error=…`, usually with an
            // `error_description` worth showing the human. Both are attacker-influenced, so
            // they are escaped when the page is built and length-capped so a callback URL
            // cannot smuggle an arbitrarily large body into our response.
            if let Some(error) = params.iter().find(|(k, _)| k == "error") {
                let error_value = clip(&error.1);
                let description = params
                    .iter()
                    .find(|(k, _)| k == "error_description")
                    .map(|(_, v)| clip(v))
                    .filter(|v| !v.is_empty());
                let detail = match &description {
                    Some(description) => format!("{error_value}: {description}"),
                    None => error_value.clone(),
                };
                write_page(
                    &mut socket,
                    "200 OK",
                    &failure_page(&format!("The provider refused the login ({detail}).")),
                )
                .await;
                return Err(oauth_error(format!(
                    "authorization denied by provider: {detail}"
                )));
            }

            let Some(code) = code.filter(|c| !c.is_empty()) else {
                write_page(
                    &mut socket,
                    "200 OK",
                    &failure_page("The callback carried no authorization code."),
                )
                .await;
                return Err(oauth_error(
                    "loopback callback arrived without a code; nothing to exchange",
                ));
            };

            write_page(&mut socket, "200 OK", &success_page(label)).await;
            return Ok(Callback {
                code,
                state: returned_state,
                port: self.port,
            });
        }
    }
}

/// Longest one loopback connection may take to deliver its request head.
const HEAD_READ_LIMIT: Duration = Duration::from_secs(10);

/// Write one small HTTP response and close. Write failures mean the browser already left —
/// there is nobody left to tell, so they are not errors.
async fn write_page(socket: &mut TcpStream, status: &str, html: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// What the driver does next after one device-code poll.
#[derive(Debug, Clone, PartialEq)]
pub enum PollPlan {
    /// Sleep this long, then poll again (the deadline has not passed).
    Wait(Duration),
    /// Terminal: stop polling and hand this outcome back. `Pending` never produces this.
    Stop(DevicePoll),
}

/// Device-code pacing: the pure half of RFC 8628 polling.
///
/// Time is *injected* (`advance`), never read from a clock, so the schedule — including
/// `slow_down` back-off and the expiry cutoff — is fully testable offline. The driver
/// ([`drive_device_polls`]) is the only part that sleeps.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceSchedule {
    /// The interval the provider asked for at device-code issuance.
    base: Duration,
    /// The current interval: grows on `slow_down`.
    interval: Duration,
    /// Injected elapsed time since issuance.
    elapsed: Duration,
    /// The device code's lifetime (`expires_in`).
    expires_in: Duration,
}

impl DeviceSchedule {
    /// How far `slow_down` pushes the interval back, per GitHub's device endpoint (its
    /// documented response to `slow_down` is "the interval must be increased by 5 seconds";
    /// RFC 8628 §3.5 likewise requires an increased interval without dictating the step).
    pub const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);

    /// Start from the provider's `interval` and `expires_in`.
    pub fn new(interval: Duration, expires_in: Duration) -> Self {
        Self {
            base: interval,
            interval,
            elapsed: Duration::ZERO,
            expires_in,
        }
    }

    /// The current minimum spacing between polls.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Injected elapsed time.
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Move the injected clock forward — the driver calls this after sleeping what `Wait`
    /// asked for; tests call it directly.
    pub fn advance(&mut self, dt: Duration) {
        self.elapsed = self.elapsed.saturating_add(dt);
    }

    /// Whether the device code has outlived `expires_in`.
    pub fn expired(&self) -> bool {
        self.elapsed >= self.expires_in
    }

    /// Apply one poll outcome and return the driver's next action.
    ///
    /// Outcome precedence: a terminal answer (`Success`, `AccessDenied`, `ExpiredToken`,
    /// `Failed`) is honored as given — the server's word beats our arithmetic — while the two
    /// progress answers consult the deadline. `SlowDown` grows the interval *and* restarts the
    /// wait from the new interval; forgetting the growth is how a client gets its poll rate
    /// limited into a stall.
    pub fn apply(&mut self, outcome: &DevicePoll) -> PollPlan {
        match outcome {
            DevicePoll::Success(tokens) => PollPlan::Stop(DevicePoll::Success(tokens.clone())),
            DevicePoll::AccessDenied => PollPlan::Stop(DevicePoll::AccessDenied),
            DevicePoll::ExpiredToken => PollPlan::Stop(DevicePoll::ExpiredToken),
            DevicePoll::Failed { message } => PollPlan::Stop(DevicePoll::Failed {
                message: message.clone(),
            }),
            DevicePoll::Pending => {
                if self.expired() {
                    PollPlan::Stop(DevicePoll::ExpiredToken)
                } else {
                    PollPlan::Wait(self.interval)
                }
            }
            DevicePoll::SlowDown => {
                self.interval = self
                    .interval
                    .saturating_add(Self::SLOW_DOWN_STEP)
                    .max(self.base.saturating_add(Self::SLOW_DOWN_STEP));
                if self.expired() {
                    PollPlan::Stop(DevicePoll::ExpiredToken)
                } else {
                    PollPlan::Wait(self.interval)
                }
            }
            DevicePoll::Waiting {
                interval_seconds,
                slow_down,
            } => {
                let next = Duration::from_secs((*interval_seconds).max(1));
                self.interval = if *slow_down {
                    self.interval.saturating_add(Self::SLOW_DOWN_STEP).max(next)
                } else {
                    next
                };
                if self.expired() {
                    PollPlan::Stop(DevicePoll::ExpiredToken)
                } else {
                    PollPlan::Wait(self.interval)
                }
            }
        }
    }
}

/// Drive a device flow to completion: poll, sleep per the schedule, stop on a terminal outcome
/// or the overall deadline.
///
/// This is the I/O half — every decision about *when* and *whether* belongs to
/// [`DeviceSchedule`], which the tests exercise without a socket.
pub async fn drive_device_polls(
    platform: &dyn OAuthPlatform,
    authorization: &DeviceAuthorization,
    interval: Duration,
    expires_in: Duration,
) -> Result<DevicePoll> {
    let mut schedule = DeviceSchedule::new(interval, expires_in);
    loop {
        // The first poll happens one interval after issuance, as the device endpoint asks;
        // every later wait uses the schedule's current interval, which `SlowDown` has grown.
        // The injected clock advances only when we actually sleep, so `expired()` tracks the
        // deadline instead of drifting ahead of it.
        // Cap the wait at the code's remaining lifetime: a provider-supplied interval larger
        // than `expires_in` would otherwise park the login for the whole interval. The 1s floor
        // stops a zero interval from becoming a hot poll loop against the provider.
        let remaining = expires_in.saturating_sub(schedule.elapsed());
        let wait = schedule
            .interval()
            .min(remaining)
            .max(Duration::from_secs(1));
        tokio::time::sleep(wait).await;
        schedule.advance(wait);
        if schedule.expired() {
            return Ok(DevicePoll::ExpiredToken);
        }

        let outcome = platform.device_poll(authorization).await?;
        match schedule.apply(&outcome) {
            // Next iteration sleeps `schedule.interval()`, which is exactly the Wait value
            // (Pending keeps it, SlowDown grew it) — advancing here would double-count.
            PollPlan::Wait(_) => {}
            PollPlan::Stop(final_outcome) => return Ok(final_outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(port: u16, target: &str) -> String {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        socket
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut reply = Vec::new();
        let _ = socket.read_to_end(&mut reply).await;
        String::from_utf8_lossy(&reply).into_owned()
    }

    #[tokio::test]
    async fn a_stray_callback_does_not_end_the_login() {
        let ports = RedirectPorts {
            host: "127.0.0.1",
            primary: 0,
            fallback: None,
            path: "/cb",
        };
        let listener = Loopback::bind(ports, false).await.unwrap();
        let port = listener.port();
        let wait =
            tokio::spawn(listener.await_callback("good-state", "Test", Duration::from_secs(20)));

        assert!(get(port, "/cb?code=x&state=evil")
            .await
            .contains("State check failed"));
        assert!(get(port, "/cb?error=access_denied")
            .await
            .contains("State check failed"));
        assert!(get(port, "/cb?code=real&state=good-state")
            .await
            .contains("Sign-in complete"));
        let callback = wait.await.unwrap().unwrap();
        assert_eq!(callback.code, "real");
    }
}
