use std::io;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method, Uri};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::quota::registry::QuotaAccount;

pub fn is_metadata_host(host: &str) -> bool {
    let bare = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if matches!(
        bare.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) {
        return true;
    }
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                let segs = v6.segments();
                (segs[0] & 0xffc0) == 0xfe80
                    || v6 == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().unwrap()
                    || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_link_local())
            }
        };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::is_metadata_host;

    #[test]
    fn metadata_and_link_local_hosts_are_rejected() {
        for host in [
            "169.254.169.254",
            "169.254.0.1",
            "fe80::1",
            "fd00:ec2::254",
            "metadata.google.internal",
            "metadata.goog",
            "METADATA.GOOGLE.INTERNAL",
            "[fe80::1]",
        ] {
            assert!(is_metadata_host(host), "{host} must be rejected");
        }
        for host in [
            "api.example.com",
            "127.0.0.1",
            "100.88.142.8",
            "2606:4700:4700::1111",
            "metadata.example.com",
        ] {
            assert!(!is_metadata_host(host), "{host} must be allowed");
        }
    }
}

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

const MAX_RESPONSE_BODY: usize = 8 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct QuotaRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for QuotaRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("QuotaRequest")
            .field("method", &self.method)
            .field("url", &self.url.split('?').next().unwrap_or(&self.url))
            .field("header_names", &names)
            .field("body_len", &self.body.len())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl QuotaRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: Method::GET,
            url: url.into(),
            headers: Vec::new(),
            body: Bytes::new(),
            timeout: None,
        }
    }

    pub fn post_json(url: impl Into<String>, body: impl Into<Bytes>) -> Self {
        Self {
            method: Method::POST,
            url: url.into(),
            headers: vec![(
                CONTENT_TYPE.as_str().to_owned(),
                "application/json".to_owned(),
            )],
            body: body.into(),
            timeout: None,
        }
    }

    pub fn method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn bearer(self, token: &str) -> Self {
        self.header("authorization", format!("Bearer {token}"))
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl QuotaResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let wanted = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(existing, _)| *existing == wanted)
            .map(|(_, value)| value.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Result<serde_json::Value> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    pub fn retry_after_millis(&self) -> Option<i64> {
        let raw = self.header("retry-after")?.trim();
        if let Ok(seconds) = raw.parse::<u64>() {
            let delta = i64::try_from(seconds).ok()?.saturating_mul(1000);
            return Some(crate::ids::now_millis().saturating_add(delta));
        }
        crate::quota::types::parse_reset_time_str(raw)
    }
}

#[async_trait]
pub trait QuotaHttp: Send + Sync + std::fmt::Debug {
    async fn request(&self, request: QuotaRequest) -> Result<QuotaResponse>;
}

type HttpsClient = LegacyClient<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub struct HyperQuotaHttp {
    client: HttpsClient,
    default_timeout: Duration,
}

impl HyperQuotaHttp {
    pub fn new() -> Result<Self> {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(default_timeout: Duration) -> Result<Self> {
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
        let client = LegacyClient::builder(TokioExecutor::new()).build(https);
        Ok(Self {
            client,
            default_timeout,
        })
    }

    pub fn shared() -> Result<&'static HyperQuotaHttp> {
        static HTTP: OnceLock<HyperQuotaHttp> = OnceLock::new();
        if let Some(existing) = HTTP.get() {
            return Ok(existing);
        }
        let built = Self::new()?;
        Ok(HTTP.get_or_init(|| built))
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }
}

impl std::fmt::Debug for HyperQuotaHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyperQuotaHttp")
            .field("default_timeout", &self.default_timeout)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl QuotaHttp for HyperQuotaHttp {
    async fn request(&self, request: QuotaRequest) -> Result<QuotaResponse> {
        let QuotaRequest {
            method,
            url,
            headers,
            body,
            timeout,
        } = request;

        let uri: Uri = url
            .parse()
            .map_err(|_| Error::Config("a quota request url was not a valid URI".to_owned()))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            return Err(Error::Config(
                "a quota request url must be absolute and use http or https".to_owned(),
            ));
        }
        let host = uri.host().unwrap_or("<no host>").to_owned();
        if is_metadata_host(&host) {
            return Err(Error::Config(format!(
                "refusing outbound request to link-local/metadata host `{host}`"
            )));
        }

        let mut builder = http::Request::builder().method(method).uri(uri);
        for (name, value) in &headers {
            let name = http::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                Error::Config("a quota request header name was not valid HTTP".to_owned())
            })?;
            let value = http::header::HeaderValue::from_str(value).map_err(|_| {
                Error::Config("a quota request header value was not valid HTTP".to_owned())
            })?;
            builder = builder.header(name, value);
        }
        let request = builder.body(Full::new(body)).map_err(|e| {
            Error::Io(io::Error::other(format!(
                "building a quota request for {host}: {e}"
            )))
        })?;

        let timeout = timeout.unwrap_or(self.default_timeout);
        let deadline = tokio::time::Instant::now() + timeout;
        let response = tokio::time::timeout_at(deadline, self.client.request(request))
            .await
            .map_err(|_| {
                Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out contacting {host}"),
                ))
            })?
            .map_err(|e| Error::Io(io::Error::other(format!("quota request to {host}: {e}"))))?;

        let status = response.status().as_u16();
        let response_headers = collect_headers(response.headers());

        let body = Limited::new(response.into_body(), MAX_RESPONSE_BODY);
        let collected = tokio::time::timeout_at(deadline, body.collect())
            .await
            .map_err(|_| {
                Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out reading the quota reply from {host}"),
                ))
            })?
            .map_err(|e| Error::Io(io::Error::other(format!("quota reply from {host}: {e}"))))?
            .to_bytes();

        Ok(QuotaResponse {
            status,
            headers: response_headers,
            body: collected,
        })
    }
}

fn collect_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

pub(crate) fn to_number(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    parsed.is_finite().then_some(parsed)
}

pub(crate) fn declared_base_url(account: &QuotaAccount) -> Option<&str> {
    for key in ["baseUrl", "base_url"] {
        let Some(Value::String(url)) = account.extra.get(key) else {
            continue;
        };
        if !url.trim().is_empty() {
            return Some(url.as_str());
        }
    }
    None
}

pub(crate) fn number_keys(map: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| to_number(map.get(*key)))
}
