use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::Uri;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tower::Service;

use crate::proxy::{open_tunnel, ProxyEndpoint, ProxyError, ProxyTarget, Tunnel, TunnelLimits};

#[derive(Debug)]
pub enum EgressStream {
    Plain(TcpStream),
    ProxyTls(Box<TlsStream<TcpStream>>),
    OriginTls(Box<TlsStream<TcpStream>>),
    OriginTlsOverProxyTls(Box<TlsStream<TlsStream<TcpStream>>>),
}

impl EgressStream {
    pub const fn origin_is_encrypted(&self) -> bool {
        matches!(self, Self::OriginTls(_) | Self::OriginTlsOverProxyTls(_))
    }
}

impl hyper_util::client::legacy::connect::Connection for EgressStream {
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        let alpn = match self {
            Self::OriginTls(tls) => tls.get_ref().1.alpn_protocol(),
            Self::OriginTlsOverProxyTls(tls) => tls.get_ref().1.alpn_protocol(),
            Self::Plain(_) | Self::ProxyTls(_) => None,
        };
        let connected = hyper_util::client::legacy::connect::Connected::new();
        if alpn == Some(b"h2".as_slice()) {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}

impl AsyncRead for EgressStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            Self::OriginTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            Self::OriginTlsOverProxyTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for EgressStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            Self::OriginTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            Self::OriginTlsOverProxyTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            Self::OriginTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            Self::OriginTlsOverProxyTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::ProxyTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            Self::OriginTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            Self::OriginTlsOverProxyTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

#[derive(Clone)]
pub struct ProxyConnector {
    endpoint: Arc<ProxyEndpoint>,
    limits: TunnelLimits,
    origin_tls: tokio_rustls::TlsConnector,
    proxy_tls: Option<tokio_rustls::TlsConnector>,
}

impl std::fmt::Debug for ProxyConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConnector")
            .field("endpoint", &self.endpoint.host)
            .field("port", &self.endpoint.port)
            .finish()
    }
}

impl ProxyConnector {
    pub fn new(
        endpoint: ProxyEndpoint,
        limits: TunnelLimits,
        origin_tls: tokio_rustls::TlsConnector,
        proxy_tls: Option<tokio_rustls::TlsConnector>,
    ) -> Self {
        Self {
            endpoint: Arc::new(endpoint),
            limits,
            origin_tls,
            proxy_tls,
        }
    }

    pub fn endpoint(&self) -> &ProxyEndpoint {
        &self.endpoint
    }
}

impl Service<Uri> for ProxyConnector {
    type Response = TokioIo<EgressStream>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let endpoint = Arc::clone(&self.endpoint);
        let limits = self.limits;
        let origin_tls = self.origin_tls.clone();
        let proxy_tls = self.proxy_tls.clone();

        Box::pin(async move {
            let host = uri
                .host()
                .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("the request URI {uri} has no host to tunnel to").into()
                })?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned();
            let secure = uri.scheme_str() == Some("https");
            let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
            let target = ProxyTarget::new(host.clone(), port);

            let tunnel = open_tunnel(&endpoint, &target, &limits, proxy_tls.as_ref())
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;

            let stream = match tunnel {
                Tunnel::Plain(tcp) => {
                    if !secure {
                        EgressStream::Plain(tcp)
                    } else {
                        let name = server_name(&host)?;
                        let tls = origin_tls.connect(name, tcp).await.map_err(
                            |e| -> Box<dyn std::error::Error + Send + Sync> {
                                format!("the TLS handshake with the origin failed: {e}").into()
                            },
                        )?;
                        EgressStream::OriginTls(Box::new(tls))
                    }
                }
                Tunnel::ProxyTls(tls) => {
                    if !secure {
                        EgressStream::ProxyTls(tls)
                    } else {
                        let name = server_name(&host)?;
                        let tls = origin_tls.connect(name, *tls).await.map_err(
                            |e| -> Box<dyn std::error::Error + Send + Sync> {
                                format!("the TLS handshake with the origin failed: {e}").into()
                            },
                        )?;
                        EgressStream::OriginTlsOverProxyTls(Box::new(tls))
                    }
                }
            };
            Ok(TokioIo::new(stream))
        })
    }
}

fn server_name(
    host: &str,
) -> Result<rustls::pki_types::ServerName<'static>, Box<dyn std::error::Error + Send + Sync>> {
    rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(
        |e| -> Box<dyn std::error::Error + Send + Sync> {
            format!("`{host}` is not a valid TLS server name: {e}").into()
        },
    )
}

#[derive(Debug)]
pub struct ProxyDialError(pub ProxyError);

impl std::fmt::Display for ProxyDialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the proxy could not be reached: {}", self.0)
    }
}

impl std::error::Error for ProxyDialError {}
