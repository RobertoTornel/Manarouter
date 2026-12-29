use bytes::Bytes;
use clap::Subcommand;
use http::Method;
use mr_core::model::Provider;

use crate::output::{redact_text, require_provider, CliError, Table};
use crate::provider::{apply_query_credential, net, parse_header};
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum RawCmd {
    #[command(about = "Send one custom request.")]
    Send(SendArgs),
}

#[derive(clap::Args, Debug)]
pub struct SendArgs {
    #[arg(help = "Provider id whose base_url and credential are used.")]
    pub provider: String,
    #[arg(long, value_name = "METHOD", default_value = "POST", help = "HTTP method: GET, POST, PUT, PATCH, DELETE, ...")]
    pub method: String,
    #[arg(help = "Path appended to the provider base_url (/v1/loras), or an absolute http(s) URL.")]
    pub path: String,
    #[arg(
        long,
        value_name = "ORIGIN",
        help = "Also allow this exact origin (scheme, host, and optional port) to receive provider credentials."
    )]
    pub allow_origin: Option<String>,
    #[arg(
        long = "header",
        value_name = "NAME: VALUE",
        help = "Repeatable extra request header: --header \"name: value\"."
    )]
    pub header: Vec<String>,
    #[arg(long, value_name = "TEXT", help = "Request body as inline text.")]
    pub body: Option<String>,
    #[arg(
        long = "body-file",
        value_name = "PATH",
        conflicts_with = "body",
        help = "Read the request body from a file (raw bytes; any file type)."
    )]
    pub body_file: Option<String>,
    #[arg(
        long = "body-stdin",
        conflicts_with_all = ["body", "body_file"],
        help = "Read the request body from stdin until EOF (paste, then Ctrl-D)."
    )]
    pub body_stdin: bool,
    #[arg(
        long = "max-body",
        value_name = "BYTES",
        help = "Cap on the response body in bytes (default 1 MiB)."
    )]
    pub max_body: Option<usize>,
    #[arg(
        long = "timeout-ms",
        value_name = "MS",
        default_value_t = 60_000,
        help = "Overall timeout in milliseconds."
    )]
    pub timeout_ms: u64,
}

const DEFAULT_MAX_BODY: usize = 1024 * 1024;

fn resolve_body(
    inline: Option<&str>,
    file: Option<&str>,
    stdin: bool,
) -> Result<Option<Vec<u8>>, CliError> {
    let given = inline.is_some() as u8 + file.is_some() as u8 + stdin as u8;
    if given > 1 {
        return Err(CliError::validation(
            "--body, --body-file and --body-stdin are mutually exclusive",
        ));
    }
    if let Some(text) = inline {
        return Ok(Some(text.as_bytes().to_vec()));
    }
    if let Some(path) = file {
        return std::fs::read(path)
            .map(Some)
            .map_err(|e| CliError::failure(format!("cannot read body file {path}: {e}")));
    }
    if stdin {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| CliError::failure(format!("cannot read the body from stdin: {e}")))?;
        return Ok(Some(buf.into_bytes()));
    }
    Ok(None)
}

fn resolve_url(base: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_owned();
    }
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

fn validate_origin(base: &str, target: &str, allowed: Option<&str>) -> Result<(), CliError> {
    fn origin(uri: &str) -> Option<(http::uri::Scheme, String, u16)> {
        let uri = uri.parse::<http::Uri>().ok()?;
        let scheme = uri.scheme()?.clone();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        if uri.authority()?.as_str().contains('@') {
            return None;
        }
        Some((
            scheme,
            uri.host()?.to_ascii_lowercase(),
            uri.port_u16().unwrap_or(default_port),
        ))
    }

    let target = origin(target)
        .ok_or_else(|| CliError::validation("the request URL needs an HTTP or HTTPS origin"))?;
    let allowed = allowed
        .map(|value| {
            let uri = value.parse::<http::Uri>().map_err(|_| {
                CliError::validation("--allow-origin needs a scheme, host, and optional port")
            })?;
            if uri.path() != "/" || uri.query().is_some() {
                return Err(CliError::validation(
                    "--allow-origin accepts an origin without a path or query",
                ));
            }
            origin(value)
                .ok_or_else(|| CliError::validation("--allow-origin needs an HTTP or HTTPS origin"))
        })
        .transpose()?;
    if origin(base).as_ref() == Some(&target) || allowed.as_ref() == Some(&target) {
        return Ok(());
    }
    Err(CliError::validation(
        "the destination origin differs from the provider base URL; use --allow-origin for a trusted separate endpoint",
    ))
}

fn build_headers(
    p: &Provider,
    secret: &str,
    extra: &[(String, String)],
) -> Result<Vec<(String, String)>, CliError> {
    let mut out: Vec<(String, String)> = p
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    for (name, value) in crate::provider::auth_headers(p, secret)? {
        out.retain(|(existing, _)| existing != &name);
        out.push((name, value));
    }
    for (name, value) in extra {
        let lower = name.to_ascii_lowercase();
        out.retain(|(existing, _)| existing != &lower);
        out.push((lower, value.clone()));
    }
    Ok(out)
}

pub async fn run(cmd: RawCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        RawCmd::Send(a) => send(ctx, a).await,
    }
}

async fn send(ctx: &Ctx, a: SendArgs) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, &a.provider)?.clone();
    let mut url = resolve_url(&p.base_url, &a.path);
    validate_origin(&p.base_url, &url, a.allow_origin.as_deref())?;
    let secret = crate::provider::credential(ctx, &p)?;
    let body = resolve_body(a.body.as_deref(), a.body_file.as_deref(), a.body_stdin)?;

    let method = a
        .method
        .parse::<Method>()
        .map_err(|_| CliError::validation(format!("`{}` is not an HTTP method", a.method)))?;

    apply_query_credential(&mut url, &p, &secret);

    let extra: Vec<(String, String)> = a
        .header
        .iter()
        .map(|h| parse_header(h, false))
        .collect::<Result<_, _>>()?;
    let headers = build_headers(&p, &secret, &extra)?;

    let max_body = a.max_body.unwrap_or(DEFAULT_MAX_BODY);
    let timeout = std::time::Duration::from_millis(a.timeout_ms.max(1));
    let reply = net::request_bounded(
        net::client(),
        method.clone(),
        &url,
        &headers,
        body.map(Bytes::from),
        timeout,
        max_body,
    )
    .await?;

    if ctx.json {
        crate::output::print_json(&serde_json::json!({
            "provider": a.provider,
            "method": method.as_str(),
            "url": net::shown(&url),
            "status": reply.status.as_u16(),
            "ok": reply.status.is_success(),
            "latency_ms": reply.elapsed.as_millis(),
            "body": reply.body,
        }))?;
        return if reply.status.is_success() {
            Ok(())
        } else {
            Err(CliError::failure(format!(
                "upstream answered {}",
                reply.status.as_u16()
            )))
        };
    }

    let mut t = Table::new(["FIELD", "VALUE"]);
    t.row(vec![
        "request".to_owned(),
        format!("{} {}", method.as_str(), net::shown(&url)),
    ]);
    t.row(vec![
        "status".to_owned(),
        format!(
            "{} {}",
            reply.status.as_u16(),
            reply.status.canonical_reason().unwrap_or("")
        ),
    ]);
    t.row(vec![
        "latency".to_owned(),
        format!("{}ms", reply.elapsed.as_millis()),
    ]);
    t.print();

    if !reply.body.trim().is_empty() {
        println!();
        println!("{}", redact_text(&reply.body));
    }

    if reply.status.is_success() {
        Ok(())
    } else {
        Err(CliError::failure(format!(
            "upstream answered {}",
            reply.status.as_u16()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_credentials_require_the_provider_origin_or_an_explicit_opt_in() {
        let base = "https://provider.test/v1";
        assert!(validate_origin(base, "https://provider.test:443/status", None).is_ok());
        assert!(validate_origin(base, "http://provider.test/status", None).is_err());
        assert!(validate_origin(base, "https://provider.test:8443/status", None).is_err());
        assert!(validate_origin(
            base,
            "https://control.test/status",
            Some("https://control.test")
        )
        .is_ok());
    }
}
