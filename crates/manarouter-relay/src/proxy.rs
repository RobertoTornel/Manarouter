use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use mr_core::config::ProxyConfig;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_REPLY_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunnelLimits {
    pub connect_timeout: Duration,
    pub reply_timeout: Duration,
    pub max_reply_bytes: usize,
}

impl Default for TunnelLimits {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            reply_timeout: DEFAULT_REPLY_TIMEOUT,
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyScheme {
    Http,
    Https,
    Socks4,
    Socks5,
    Socks5h,
}

impl ProxyScheme {
    pub const NAMES: [&'static str; 5] = ["http", "https", "socks4", "socks5", "socks5h"];

    pub fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "socks4" => Some(Self::Socks4),
            "socks5" => Some(Self::Socks5),
            "socks5h" => Some(Self::Socks5h),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks4 => "socks4",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    pub const fn is_tls(self) -> bool {
        matches!(self, Self::Https)
    }

    pub const fn resolves_at_proxy(self) -> bool {
        matches!(self, Self::Socks5h)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ProxyAuth {
    username: String,
    password: String,
}

impl ProxyAuth {
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, ProxyUrlError> {
        let username = username.into();
        let password = password.into();
        if username.is_empty() {
            return Err(ProxyUrlError::EmptyUsername);
        }
        for (field, value) in [("username", &username), ("password", &password)] {
            if value.chars().any(|c| c.is_control()) {
                return Err(ProxyUrlError::AuthControlCharacter { field });
            }
        }
        Ok(Self { username, password })
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    fn basic_authorization(&self) -> String {
        let mut plain = String::with_capacity(self.username.len() + self.password.len() + 1);
        plain.push_str(&self.username);
        plain.push(':');
        plain.push_str(&self.password);
        format!("Basic {}", base64(plain.as_bytes()))
    }
}

impl fmt::Debug for ProxyAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyAuth")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyEndpoint {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub auth: Option<ProxyAuth>,
}

impl ProxyEndpoint {
    pub fn parse(url: &str) -> Result<Self, ProxyUrlError> {
        let url = url.trim();
        if url.is_empty() {
            return Err(ProxyUrlError::Empty);
        }
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| ProxyUrlError::MissingScheme {
                expected: ProxyScheme::NAMES.join(", "),
            })?;
        if scheme.trim().is_empty() {
            return Err(ProxyUrlError::MissingScheme {
                expected: ProxyScheme::NAMES.join(", "),
            });
        }
        let scheme =
            ProxyScheme::parse(scheme).ok_or_else(|| ProxyUrlError::UnsupportedScheme {
                scheme: scheme.to_ascii_lowercase(),
                expected: ProxyScheme::NAMES.join(", "),
            })?;

        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if let Some(bad) = rest.find(['/', '?', '#']) {
            return Err(ProxyUrlError::NotAnEndpoint { at: bad });
        }

        let (userinfo, authority) = match rest.rsplit_once('@') {
            Some((userinfo, authority)) => (Some(userinfo), authority),
            None => (None, rest),
        };
        let (host, port) = parse_authority(authority, None)?;
        let auth = match userinfo {
            None => None,
            Some(userinfo) => {
                let (user, password) = match userinfo.split_once(':') {
                    Some((user, password)) => (user, password),
                    None => (userinfo, ""),
                };
                Some(ProxyAuth::new(user, password)?)
            }
        };
        Ok(Self {
            scheme,
            host,
            port,
            auth,
        })
    }

    pub fn from_config(proxy: &ProxyConfig, password: Option<&str>) -> Result<Self, ProxyUrlError> {
        let endpoint = Self::parse(&proxy.url)?;
        endpoint.with_auth(proxy.username.as_deref(), password, &proxy.id)
    }

    pub fn from_plan(
        plan: &mr_core::snapshot::ProxyPlan,
        password: Option<&str>,
    ) -> Result<Self, ProxyUrlError> {
        let endpoint = Self::parse(&plan.url)?;
        endpoint.with_auth(plan.username.as_deref(), password, &plan.id)
    }

    fn with_auth(
        mut self,
        username: Option<&str>,
        password: Option<&str>,
        id: &str,
    ) -> Result<Self, ProxyUrlError> {
        match (username, password) {
            (Some(username), None) if self.scheme == ProxyScheme::Socks4 => {
                self.auth = Some(ProxyAuth::new(username, "")?);
            }
            (Some(username), Some(password)) => {
                self.auth = Some(ProxyAuth::new(username, password)?);
            }
            (Some(_), None) => {
                return Err(ProxyUrlError::MissingProxyPassword {
                    proxy: id.to_owned(),
                });
            }
            (None, Some(_)) => {
                return Err(ProxyUrlError::PasswordWithoutUsername {
                    proxy: id.to_owned(),
                });
            }
            (None, None) => {}
        }
        Ok(self)
    }

    pub fn authority(&self) -> String {
        format_authority(&self.host, self.port)
    }

    pub fn dial_target(&self) -> (&str, u16) {
        (self.host.as_str(), self.port)
    }

    pub fn pool_key(&self) -> String {
        let credential = match &self.auth {
            Some(auth) => {
                let mut hasher = Sha256::new();
                hasher.update(auth.username().as_bytes());
                hasher.update(b"\x00");
                hasher.update(auth.password().as_bytes());
                let digest = hasher.finalize();
                let mut hex = String::with_capacity(16);
                for byte in &digest[..8] {
                    hex.push_str(&format!("{byte:02x}"));
                }
                format!("{}:{hex}", auth.username())
            }
            None => String::new(),
        };
        format!(
            "{}://{}:{}/{}",
            self.scheme.as_str(),
            self.host,
            self.port,
            credential
        )
    }
}

impl std::str::FromStr for ProxyEndpoint {
    type Err = ProxyUrlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn parse_authority(
    authority: &str,
    default_port: Option<u16>,
) -> Result<(String, u16), ProxyUrlError> {
    if authority.is_empty() {
        return Err(ProxyUrlError::MissingHost {
            url: authority.to_owned(),
        });
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| ProxyUrlError::UnclosedIpv6 {
                authority: authority.to_owned(),
            })?;
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(ProxyUrlError::InvalidHost {
                host: host.to_owned(),
            });
        }
        let port = if tail.is_empty() {
            default_port.ok_or_else(|| ProxyUrlError::MissingPort {
                authority: authority.to_owned(),
            })?
        } else {
            let port = tail
                .strip_prefix(':')
                .ok_or_else(|| ProxyUrlError::InvalidPort {
                    port: tail.to_owned(),
                })?;
            parse_port(port)?
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, parse_port(port)?),
            None => (
                authority,
                default_port.ok_or_else(|| ProxyUrlError::MissingPort {
                    authority: authority.to_owned(),
                })?,
            ),
        }
    };
    if host.is_empty() {
        return Err(ProxyUrlError::MissingHost {
            url: authority.to_owned(),
        });
    }
    if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ProxyUrlError::InvalidHost {
            host: host.to_owned(),
        });
    }
    if !authority.starts_with('[') && host.parse::<Ipv6Addr>().is_ok() {
        return Err(ProxyUrlError::Ipv6NeedsBrackets {
            host: host.to_owned(),
        });
    }
    Ok((host.to_owned(), port))
}

fn parse_port(port: &str) -> Result<u16, ProxyUrlError> {
    match port.parse::<u16>() {
        Ok(0) | Err(_) => Err(ProxyUrlError::InvalidPort {
            port: port.to_owned(),
        }),
        Ok(port) => Ok(port),
    }
}

fn format_authority(host: &str, port: u16) -> String {
    if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyTarget {
    pub host: String,
    pub port: u16,
}

impl ProxyTarget {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    pub fn from_url(url: &str) -> Result<Self, ProxyUrlError> {
        let url = url.trim();
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| ProxyUrlError::MissingScheme {
                expected: "http, https".to_owned(),
            })?;
        let default_port = match scheme.to_ascii_lowercase().as_str() {
            "http" => 80,
            "https" => 443,
            other => {
                return Err(ProxyUrlError::UnsupportedScheme {
                    scheme: other.to_owned(),
                    expected: "http, https".to_owned(),
                });
            }
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let authority = match authority.rsplit_once('@') {
            Some((_, host)) => host,
            None => authority,
        };
        let (host, port) = parse_authority(authority, Some(default_port))?;
        Ok(Self { host, port })
    }

    pub fn authority(&self) -> String {
        format_authority(&self.host, self.port)
    }

    fn ip(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }
}

pub enum Tunnel {
    Plain(TcpStream),
    ProxyTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl Tunnel {
    pub const fn is_encrypted(&self) -> bool {
        matches!(self, Self::ProxyTls(_))
    }

    pub fn tcp_stream(&self) -> Option<&TcpStream> {
        match self {
            Self::Plain(stream) => Some(stream),
            Self::ProxyTls(_) => None,
        }
    }

    pub fn into_tcp_stream(self) -> Result<TcpStream, Self> {
        match self {
            Self::Plain(stream) => Ok(stream),
            tunnel @ Self::ProxyTls(_) => Err(tunnel),
        }
    }
}

impl fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Plain(_) => "Tunnel::Plain",
            Self::ProxyTls(_) => "Tunnel::ProxyTls",
        })
    }
}

impl AsyncRead for Tunnel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Tunnel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyUrlError {
    #[error("proxy url is empty")]
    Empty,
    #[error("proxy url must include a scheme (one of {expected})")]
    MissingScheme {
        expected: String,
    },
    #[error("unsupported proxy scheme `{scheme}` (expected one of {expected})")]
    UnsupportedScheme {
        scheme: String,
        expected: String,
    },
    #[error("proxy url names no host: `{url}`")]
    MissingHost {
        url: String,
    },
    #[error("proxy url `{authority}` must include a port")]
    MissingPort {
        authority: String,
    },
    #[error("proxy url has an invalid port `{port}`")]
    InvalidPort {
        port: String,
    },
    #[error("proxy url has an invalid host `{host}`")]
    InvalidHost {
        host: String,
    },
    #[error(
        "proxy url host `{host}` is an IPv6 literal and must be bracketed, as in `[{host}]:1080`"
    )]
    Ipv6NeedsBrackets {
        host: String,
    },
    #[error("proxy url `{authority}` has an unclosed `[` for an IPv6 host")]
    UnclosedIpv6 {
        authority: String,
    },
    #[error(
        "proxy url contains a path, query, or fragment (first unexpected byte at offset {at})"
    )]
    NotAnEndpoint {
        at: usize,
    },
    #[error("proxy url has an empty username before `:`")]
    EmptyUsername,
    #[error(
        "proxy {field} contains a control character, which would break out of its protocol field"
    )]
    AuthControlCharacter {
        field: &'static str,
    },
    #[error("proxy `{proxy}` names a username but no password was resolved from the vault")]
    MissingProxyPassword {
        proxy: String,
    },
    #[error("proxy `{proxy}` has a password but no username")]
    PasswordWithoutUsername {
        proxy: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error(transparent)]
    Url(#[from] ProxyUrlError),
    #[error("proxy i/o: {0}")]
    Io(#[from] io::Error),
    #[error("proxy connect timeout after {0:?}")]
    ConnectTimeout(Duration),
    #[error("proxy did not answer within {after:?} while {phase}")]
    ReplyTimeout {
        phase: &'static str,
        after: Duration,
    },
    #[error("proxy closed the connection while {0}")]
    Closed(&'static str),
    #[error("proxy reply exceeded {0} bytes")]
    ReplyTooLong(usize),
    #[error("proxy refused `CONNECT {target}`: {status} {reason}")]
    HttpStatus {
        target: String,
        status: u16,
        reason: String,
    },
    #[error("proxy requires authentication for `CONNECT {target}`: {status} {reason}")]
    HttpAuthRequired {
        target: String,
        status: u16,
        reason: String,
    },
    #[error("proxy sent a malformed HTTP reply: {0}")]
    HttpMalformed(String),
    #[error("socks: unsupported protocol version {0}")]
    SocksVersion(u8),
    #[error("socks5: proxy accepted none of the offered authentication methods")]
    SocksMethodRejected,
    #[error("socks5: proxy selected authentication method {0:#04x}, which was not offered")]
    SocksMethodNotOffered(u8),
    #[error("socks5: proxy requires username/password authentication but none is configured")]
    SocksAuthMissing,
    #[error("socks5: authentication rejected (status {0:#04x})")]
    SocksAuthFailed(u8),
    #[error("socks5: {reason} (reply code {code:#04x})")]
    SocksReply {
        code: u8,
        reason: &'static str,
    },
    #[error("socks5: reply uses address type {0:#04x}, which this client cannot frame")]
    SocksAddressType(u8),
    #[error("socks4: {reason} (code {code:#04x})")]
    Socks4Reply {
        code: u8,
        reason: &'static str,
    },
    #[error("socks4: proxy returned version {0:#04x}")]
    Socks4Version(u8),
    #[error("target host is longer than the {0}-byte limit of this protocol")]
    HostTooLong(usize),
    #[error("proxy credential is longer than the {0}-byte limit of SOCKS5")]
    CredentialTooLong(usize),
    #[error("could not resolve `{host}` for a socks5 proxy: {message}")]
    Resolve {
        host: String,
        message: String,
    },
    #[error("resolving target `{1}` through the local resolver timed out after {0:?}")]
    ResolveTimeout(Duration, String),
    #[error(
        "an https proxy needs a TLS connector for the proxy hop; pass one to `open_tunnel`, or dial
         with `dial_proxy`, wrap the stream yourself, and call `http_connect_over`"
    )]
    TlsConnectorRequired,
    #[error("tls to the proxy failed: {0}")]
    Tls(String),
}

impl ProxyError {
    pub fn is_auth_failure(&self) -> bool {
        matches!(
            self,
            Self::HttpAuthRequired { .. }
                | Self::SocksAuthFailed(_)
                | Self::SocksMethodRejected
                | Self::SocksAuthMissing
        )
    }

    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Io(_)
                | Self::ConnectTimeout(_)
                | Self::ReplyTimeout { .. }
                | Self::Closed(_)
                | Self::SocksReply { .. }
                | Self::Socks4Reply { .. }
                | Self::HttpStatus { .. }
                | Self::ResolveTimeout(_, _)
        )
    }
}

pub async fn dial_proxy(
    endpoint: &ProxyEndpoint,
    limits: &TunnelLimits,
) -> Result<TcpStream, ProxyError> {
    let (host, port) = endpoint.dial_target();
    let connect = TcpStream::connect((host, port));
    let stream = timeout(limits.connect_timeout, connect)
        .await
        .map_err(|_| ProxyError::ConnectTimeout(limits.connect_timeout))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

pub async fn open_tunnel(
    endpoint: &ProxyEndpoint,
    target: &ProxyTarget,
    limits: &TunnelLimits,
    proxy_tls: Option<&tokio_rustls::TlsConnector>,
) -> Result<Tunnel, ProxyError> {
    if endpoint.scheme.is_tls() && proxy_tls.is_none() {
        return Err(ProxyError::TlsConnectorRequired);
    }
    let mut stream = dial_proxy(endpoint, limits).await?;
    match endpoint.scheme {
        ProxyScheme::Http => {
            http_connect_over(&mut stream, target, endpoint.auth.as_ref(), limits).await?;
            Ok(Tunnel::Plain(stream))
        }
        ProxyScheme::Https => {
            let connector = proxy_tls.ok_or(ProxyError::TlsConnectorRequired)?;
            let server_name = rustls::pki_types::ServerName::try_from(endpoint.host.clone())
                .map_err(|e| {
                    ProxyError::Tls(format!(
                        "`{}` is not a valid TLS server name: {e}",
                        endpoint.host
                    ))
                })?;
            let mut tls = connector
                .connect(server_name, stream)
                .await
                .map_err(|e| ProxyError::Tls(e.to_string()))?;
            http_connect_over(&mut tls, target, endpoint.auth.as_ref(), limits).await?;
            Ok(Tunnel::ProxyTls(Box::new(tls)))
        }
        ProxyScheme::Socks4 => {
            socks4_connect_over(&mut stream, target, endpoint.auth.as_ref(), limits).await?;
            Ok(Tunnel::Plain(stream))
        }
        ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
            socks5_connect_over(
                &mut stream,
                target,
                endpoint.auth.as_ref(),
                endpoint.scheme.resolves_at_proxy(),
                limits,
            )
            .await?;
            Ok(Tunnel::Plain(stream))
        }
    }
}

pub async fn http_connect_over<S>(
    stream: &mut S,
    target: &ProxyTarget,
    auth: Option<&ProxyAuth>,
    limits: &TunnelLimits,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let authority = target.authority();
    let mut request = String::with_capacity(96 + authority.len() * 2);
    request.push_str("CONNECT ");
    request.push_str(&authority);
    request.push_str(" HTTP/1.1\r\nHost: ");
    request.push_str(&authority);
    request.push_str("\r\n");
    if let Some(auth) = auth {
        request.push_str("Proxy-Authorization: ");
        request.push_str(&auth.basic_authorization());
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    write_all_timed(
        stream,
        request.as_bytes(),
        limits,
        "sending the CONNECT request",
    )
    .await?;

    let head = read_http_head(stream, limits).await?;
    let (status, reason) = parse_status_line(&head)?;
    match status {
        200..=299 => Ok(()),
        407 => Err(ProxyError::HttpAuthRequired {
            target: authority,
            status,
            reason,
        }),
        _ => Err(ProxyError::HttpStatus {
            target: authority,
            status,
            reason,
        }),
    }
}

async fn read_http_head<S>(stream: &mut S, limits: &TunnelLimits) -> Result<Vec<u8>, ProxyError>
where
    S: AsyncRead + Unpin,
{
    const TERMINATOR: &[u8] = b"\r\n\r\n";
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = timeout(limits.reply_timeout, stream.read(&mut byte))
            .await
            .map_err(|_| ProxyError::ReplyTimeout {
                phase: "reading the CONNECT reply",
                after: limits.reply_timeout,
            })?
            .map_err(ProxyError::Io)?;
        if n == 0 {
            return Err(ProxyError::Closed("reading the CONNECT reply"));
        }
        head.push(byte[0]);
        if head.ends_with(TERMINATOR) {
            head.truncate(head.len() - TERMINATOR.len());
            return Ok(head);
        }
        if head.len() > limits.max_reply_bytes {
            return Err(ProxyError::ReplyTooLong(limits.max_reply_bytes));
        }
    }
}

fn parse_status_line(head: &[u8]) -> Result<(u16, String), ProxyError> {
    let end = find_subslice(head, b"\r\n").unwrap_or(head.len());
    let line = std::str::from_utf8(&head[..end])
        .map_err(|_| ProxyError::HttpMalformed("status line is not valid UTF-8".to_owned()))?;
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(ProxyError::HttpMalformed(format!(
            "expected an HTTP status line, got `{line}`"
        )));
    }
    let status = parts
        .next()
        .ok_or_else(|| {
            ProxyError::HttpMalformed(format!("status line `{line}` has no status code"))
        })?
        .parse::<u16>()
        .map_err(|_| {
            ProxyError::HttpMalformed(format!("status code in `{line}` is not a number"))
        })?;
    if !(100..=599).contains(&status) {
        return Err(ProxyError::HttpMalformed(format!(
            "status code {status} is outside 100..=599"
        )));
    }
    let reason = parts.next().unwrap_or_default().trim().to_owned();
    Ok((status, reason))
}

pub async fn socks5_connect_over<S>(
    stream: &mut S,
    target: &ProxyTarget,
    auth: Option<&ProxyAuth>,
    resolves_at_proxy: bool,
    limits: &TunnelLimits,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const VERSION: u8 = 0x05;
    const METHOD_NO_AUTH: u8 = 0x00;
    const METHOD_USER_PASS: u8 = 0x02;
    const METHOD_NONE_ACCEPTABLE: u8 = 0xFF;
    const CMD_CONNECT: u8 = 0x01;
    const ATYP_IPV4: u8 = 0x01;
    const ATYP_DOMAIN: u8 = 0x03;
    const ATYP_IPV6: u8 = 0x04;

    let greeting: [u8; 3] = match auth {
        Some(_) => [VERSION, 1, METHOD_USER_PASS],
        None => [VERSION, 1, METHOD_NO_AUTH],
    };
    write_all_timed(stream, &greeting, limits, "sending the SOCKS5 greeting").await?;
    let mut method = [0u8; 2];
    read_exact_timed(stream, &mut method, limits, "the SOCKS5 method reply").await?;
    if method[0] != VERSION {
        return Err(ProxyError::SocksVersion(method[0]));
    }
    match (method[1], auth) {
        (METHOD_NO_AUTH, None) => {}
        (METHOD_USER_PASS, Some(auth)) => socks5_authenticate(stream, auth, limits).await?,
        (METHOD_USER_PASS, None) => return Err(ProxyError::SocksAuthMissing),
        (METHOD_NONE_ACCEPTABLE, _) => return Err(ProxyError::SocksMethodRejected),
        (other, _) => return Err(ProxyError::SocksMethodNotOffered(other)),
    }

    let mut request = Vec::with_capacity(32);
    request.extend_from_slice(&[VERSION, CMD_CONNECT, 0x00]);
    match (resolves_at_proxy, target.ip()) {
        (false, Some(IpAddr::V4(ip))) => {
            request.push(ATYP_IPV4);
            request.extend_from_slice(&ip.octets());
        }
        (false, Some(IpAddr::V6(ip))) => {
            request.push(ATYP_IPV6);
            request.extend_from_slice(&ip.octets());
        }
        (true, _) | (false, None) => {
            let host = if resolves_at_proxy {
                target.host.as_str()
            } else {
                return socks5_connect_resolved(stream, target, limits).await;
            };
            if host.len() > 255 {
                return Err(ProxyError::HostTooLong(255));
            }
            request.push(ATYP_DOMAIN);
            request.push(host.len() as u8);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&target.port.to_be_bytes());
    write_all_timed(
        stream,
        &request,
        limits,
        "sending the SOCKS5 CONNECT request",
    )
    .await?;
    socks5_read_reply(stream, limits).await
}

async fn socks5_connect_resolved<S>(
    stream: &mut S,
    target: &ProxyTarget,
    limits: &TunnelLimits,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const VERSION: u8 = 0x05;
    const CMD_CONNECT: u8 = 0x01;
    const ATYP_IPV4: u8 = 0x01;
    const ATYP_IPV6: u8 = 0x04;

    let ip = timeout(limits.connect_timeout, resolve_locally(target))
        .await
        .map_err(|_| ProxyError::ResolveTimeout(limits.connect_timeout, target.host.clone()))??;
    let mut request = Vec::with_capacity(22);
    request.extend_from_slice(&[VERSION, CMD_CONNECT, 0x00]);
    match ip {
        IpAddr::V4(ip) => {
            request.push(ATYP_IPV4);
            request.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            request.push(ATYP_IPV6);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port.to_be_bytes());
    write_all_timed(
        stream,
        &request,
        limits,
        "sending the SOCKS5 CONNECT request",
    )
    .await?;
    socks5_read_reply(stream, limits).await
}

async fn socks5_authenticate<S>(
    stream: &mut S,
    auth: &ProxyAuth,
    limits: &TunnelLimits,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const AUTH_VERSION: u8 = 0x01;
    let user = auth.username().as_bytes();
    let password = auth.password().as_bytes();
    if user.len() > 255 || password.len() > 255 {
        return Err(ProxyError::CredentialTooLong(255));
    }
    let mut request = Vec::with_capacity(3 + user.len() + password.len());
    request.push(AUTH_VERSION);
    request.push(user.len() as u8);
    request.extend_from_slice(user);
    request.push(password.len() as u8);
    request.extend_from_slice(password);
    write_all_timed(
        stream,
        &request,
        limits,
        "sending the SOCKS5 username/password request",
    )
    .await?;
    let mut reply = [0u8; 2];
    read_exact_timed(
        stream,
        &mut reply,
        limits,
        "the SOCKS5 authentication reply",
    )
    .await?;
    if reply[0] != AUTH_VERSION {
        return Err(ProxyError::SocksVersion(reply[0]));
    }
    if reply[1] != 0x00 {
        return Err(ProxyError::SocksAuthFailed(reply[1]));
    }
    Ok(())
}

async fn socks5_read_reply<S>(stream: &mut S, limits: &TunnelLimits) -> Result<(), ProxyError>
where
    S: AsyncRead + Unpin,
{
    const VERSION: u8 = 0x05;
    const ATYP_IPV4: u8 = 0x01;
    const ATYP_DOMAIN: u8 = 0x03;
    const ATYP_IPV6: u8 = 0x04;

    let mut head = [0u8; 4];
    read_exact_timed(stream, &mut head, limits, "the SOCKS5 reply").await?;
    if head[0] != VERSION {
        return Err(ProxyError::SocksVersion(head[0]));
    }
    if head[1] != 0x00 {
        return Err(ProxyError::SocksReply {
            code: head[1],
            reason: socks5_reply_reason(head[1]),
        });
    }
    let skip = match head[3] {
        ATYP_IPV4 => 4 + 2,
        ATYP_IPV6 => 16 + 2,
        ATYP_DOMAIN => {
            let mut len = [0u8; 1];
            read_exact_timed(stream, &mut len, limits, "the SOCKS5 reply domain length").await?;
            usize::from(len[0]) + 2
        }
        other => return Err(ProxyError::SocksAddressType(other)),
    };
    let mut scratch = [0u8; 1 + 255 + 2];
    read_exact_timed(
        stream,
        &mut scratch[..skip],
        limits,
        "the SOCKS5 reply address",
    )
    .await?;
    Ok(())
}

pub fn socks5_reply_reason(code: u8) -> &'static str {
    match code {
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown SOCKS5 reply code",
    }
}

pub async fn socks4_connect_over<S>(
    stream: &mut S,
    target: &ProxyTarget,
    auth: Option<&ProxyAuth>,
    limits: &TunnelLimits,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const VERSION: u8 = 0x04;
    const CMD_CONNECT: u8 = 0x01;
    const REPLY_GRANTED: u8 = 0x5A;

    let userid = auth.map(ProxyAuth::username).unwrap_or_default();
    if userid.bytes().any(|b| b == 0) {
        return Err(ProxyUrlError::AuthControlCharacter { field: "username" }.into());
    }
    let ipv4 = target.host.parse::<Ipv4Addr>().ok();
    let mut request = Vec::with_capacity(16 + userid.len() + target.host.len());
    request.push(VERSION);
    request.push(CMD_CONNECT);
    request.extend_from_slice(&target.port.to_be_bytes());
    match ipv4 {
        Some(ip) => request.extend_from_slice(&ip.octets()),
        None => request.extend_from_slice(&[0, 0, 0, 1]),
    }
    request.extend_from_slice(userid.as_bytes());
    request.push(0x00);
    if ipv4.is_none() {
        if target.host.len() > 255 {
            return Err(ProxyError::HostTooLong(255));
        }
        request.extend_from_slice(target.host.as_bytes());
        request.push(0x00);
    }
    write_all_timed(
        stream,
        &request,
        limits,
        "sending the SOCKS4 CONNECT request",
    )
    .await?;
    let mut reply = [0u8; 8];
    read_exact_timed(stream, &mut reply, limits, "the SOCKS4 reply").await?;
    if reply[0] != 0x00 && reply[0] != VERSION {
        return Err(ProxyError::Socks4Version(reply[0]));
    }
    if reply[1] != REPLY_GRANTED {
        return Err(ProxyError::Socks4Reply {
            code: reply[1],
            reason: socks4_reply_reason(reply[1]),
        });
    }
    Ok(())
}

pub fn socks4_reply_reason(code: u8) -> &'static str {
    match code {
        0x5A => "request granted",
        0x5B => "request rejected or failed",
        0x5C => "request rejected: identd is unreachable",
        0x5D => "request rejected: identd could not confirm the user id",
        _ => "unknown SOCKS4 reply code",
    }
}

async fn resolve_locally(target: &ProxyTarget) -> Result<IpAddr, ProxyError> {
    if let Some(ip) = target.ip() {
        return Ok(ip);
    }
    let resolved = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await
        .map_err(|e| ProxyError::Resolve {
            host: target.host.clone(),
            message: e.to_string(),
        })?;
    resolved
        .map(|addr| addr.ip())
        .next()
        .ok_or_else(|| ProxyError::Resolve {
            host: target.host.clone(),
            message: "the resolver returned no addresses".to_owned(),
        })
}

async fn write_all_timed<S>(
    stream: &mut S,
    bytes: &[u8],
    limits: &TunnelLimits,
    phase: &'static str,
) -> Result<(), ProxyError>
where
    S: AsyncWrite + Unpin,
{
    timeout(limits.reply_timeout, stream.write_all(bytes))
        .await
        .map_err(|_| ProxyError::ReplyTimeout {
            phase,
            after: limits.reply_timeout,
        })??;
    timeout(limits.reply_timeout, stream.flush())
        .await
        .map_err(|_| ProxyError::ReplyTimeout {
            phase,
            after: limits.reply_timeout,
        })??;
    Ok(())
}

async fn read_exact_timed<S>(
    stream: &mut S,
    buf: &mut [u8],
    limits: &TunnelLimits,
    phase: &'static str,
) -> Result<(), ProxyError>
where
    S: AsyncRead + Unpin,
{
    timeout(limits.reply_timeout, stream.read_exact(buf))
        .await
        .map_err(|_| ProxyError::ReplyTimeout {
            phase,
            after: limits.reply_timeout,
        })?
        .map(|_| ())
        .map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => ProxyError::Closed(phase),
            _ => ProxyError::Io(e),
        })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

pub fn base64(input: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    STANDARD.encode(input)
}
