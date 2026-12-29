use std::net::SocketAddr;
use std::path::Path as FsPath;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;

use crate::api;
use crate::state::AppState;

pub async fn serve(state: AppState) -> Result<(), String> {
    let (host, port, tls) = {
        let config = state.current_config().await;
        (
            config.control.host.clone(),
            config.control.port,
            config.control.tls.clone(),
        )
    };

    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .map_err(|e| {
            format!(
                "cannot bind the control plane on {host}:{port}: {e}. Is another instance \
                 already listening? Change `control.port` (panel → Settings) or stop the other \
                 process."
            )
        })?;
    let bound_port = listener
        .local_addr()
        .map_err(|e| format!("the control listener has no local address: {e}"))?
        .port();

    state
        .running_ports
        .control
        .store(bound_port, std::sync::atomic::Ordering::SeqCst);
    if bound_port != port {
        tracing::warn!(
            configured = port,
            bound = bound_port,
            "control.port 0 let the operating system choose; the panel reads the real port from \
             GET /api/ports"
        );
    }

    let display_host = match host.as_str() {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_owned(),
        other if other.contains(':') && !other.starts_with('[') => format!("[{other}]"),
        other => other.to_owned(),
    };
    let scheme = if tls.is_some() { "https" } else { "http" };
    let origin = format!("{scheme}://{display_host}:{bound_port}");
    tracing::info!(
        "control plane listening on {origin} (panel: {origin}/, API: {origin}/api/health)"
    );

    crate::quota_api::spawn_quota_refresher(state.clone());
    crate::updates_api::spawn_update_checker(state.clone());
    crate::peers_api::spawn_peer_sync(state.clone());

    let application = app(state.clone());
    match tls {
        Some(files) => {
            let config = mr_core::tls::server_config(
                std::path::Path::new(&files.cert),
                std::path::Path::new(&files.key),
            )
            .map_err(|e| format!("the control plane TLS configuration is invalid: {e}"))?;
            let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
            serve_tls(listener, application, acceptor, shutdown_signal(state)).await?;
        }
        None => {
            axum::serve(
                listener,
                application.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal(state))
            .await
            .map_err(|e| format!("the control plane stopped with an error: {e}"))?;
        }
    }
    tracing::info!("control plane stopped");
    Ok(())
}

async fn serve_tls(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    acceptor: tokio_rustls::TlsAcceptor,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), String> {
    let mut shutdown = std::pin::pin!(shutdown);
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => accepted,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::debug!(error = %e, "control accept failed");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app
            .clone()
            .layer(axum::Extension(ConnectInfo(peer)))
            .layer(axum::Extension(crate::api::DirectTls));
        tasks.spawn(async move {
            match tokio::time::timeout(std::time::Duration::from_secs(10), acceptor.accept(stream))
                .await
            {
                Ok(Ok(tls_stream)) => {
                    let io = hyper_util::rt::TokioIo::new(tls_stream);
                    let service = hyper_util::service::TowerToHyperService::new(app);
                    let service =
                        hyper::server::conn::http1::Builder::new().serve_connection(io, service);
                    if let Err(e) = service.await {
                        tracing::debug!(%peer, error = %e, "a TLS connection ended with an error");
                    }
                }
                Ok(Err(e)) => tracing::debug!(%peer, error = %e, "a TLS handshake failed"),
                Err(_) => tracing::debug!(%peer, "a TLS handshake timed out"),
            }
        });
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

pub fn app(state: AppState) -> Router {
    api::guarded_router(state.clone())
        .fallback(panel_assets)
        .with_state(state)
}

async fn shutdown_signal(state: AppState) {
    state.restart.wait().await;
    tracing::info!("restart signal received; finishing in-flight requests before exiting");
}

async fn panel_assets(State(state): State<AppState>, request: Request) -> Response {
    let is_https = api::request_is_https(
        request.headers(),
        request.uri(),
        request
            .extensions()
            .get::<crate::api::DirectTls>()
            .is_some(),
        request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip()),
    );
    let path = request.uri().path();
    if path.split('/').find(|segment| !segment.is_empty()) == Some("api") {
        return api::api_not_found_response();
    }

    let Some(dir) = state.dirs.panel.as_deref() else {
        return text_response(
            StatusCode::OK,
            "text/html; charset=utf-8",
            MISSING_PANEL_PAGE.to_owned(),
        );
    };

    match panel_file(dir, path) {
        Some((file, content_type)) => match std::fs::read(&file) {
            Ok(bytes) => revalidatable(
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, content_type)],
                    bytes,
                )
                    .into_response(),
                is_https,
            ),
            Err(_) => index_or_404(dir, path, is_https),
        },
        None => index_or_404(dir, path, is_https),
    }
}

fn revalidatable(mut response: Response, is_https: bool) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        axum::http::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'",
        ),
    );
    if is_https {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            axum::http::HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    response
}

fn index_or_404(dir: &FsPath, path: &str, is_https: bool) -> Response {
    if !path.contains('.') {
        if let Ok(bytes) = std::fs::read(dir.join("index.html")) {
            return revalidatable(
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    bytes,
                )
                    .into_response(),
                is_https,
            );
        }
    }
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "not found",
    )
        .into_response()
}

fn panel_file(dir: &FsPath, path: &str) -> Option<(std::path::PathBuf, &'static str)> {
    let relative = path.strip_prefix('/').unwrap_or(path);
    let relative = if relative.is_empty() || relative.ends_with('/') {
        "index.html"
    } else {
        relative
    };
    if relative.split('/').any(|segment| {
        segment.is_empty() || segment == ".." || segment == "." || segment.contains('\\')
    }) {
        return None;
    }
    let candidate = dir.join(relative);
    if candidate.is_file() {
        let root = std::fs::canonicalize(dir).ok()?;
        let resolved = std::fs::canonicalize(&candidate).ok()?;
        if !resolved.starts_with(&root) {
            return None;
        }
        return Some((resolved, content_type(relative)));
    }
    None
}

fn content_type(file: &str) -> &'static str {
    match file.rsplit('.').next().unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn text_response(status: StatusCode, content_type: &'static str, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
}

const MISSING_PANEL_PAGE: &str = "<!doctype html>\
<html lang=\"en\"><meta charset=\"utf-8\">\
<title>Manarouter — panel not found</title>\
<body style=\"font-family:system-ui;max-width:40rem;margin:4rem auto;line-height:1.6\">\
<h1>Panel assets not found</h1>\
<p>The control plane is running, but the <code>panel/</code> directory could not be located next \
to the working directory or the executable. Copy <code>panel/</code> from the repository (or the \
release archive) next to this binary, or start the process from the repository root. The API is \
unaffected: see <code>/api/health</code>.</p>\
</body></html>";
