//! `mr raw` — send a fully custom HTTP request to one provider.
//!
//! `mr provider test` builds one canned request per dialect. That is right for "does this key
//! work" and useless for everything else: a provider endpoint the relay has never heard of, a
//! vendor-specific path (`/v1/loras`, `/v1/batches`), a body with fields no client dialect
//! knows how to set. This command sends *exactly* what you describe, to the provider's own
//! `base_url`, with the provider's own stored credential attached — so no secret has to be
//! typed, pasted, or put in a shell history entry.
//!
//! # What is not inferred
//!
//! Nothing about the body. There is no dialect-shaped default, no model field inserted, no
//! message array manufactured. The path is whatever you pass (relative to `base_url`, or an
//! absolute URL for an endpoint on the same host that is not under the base path), the method is
//! whatever you pass, and the body is the bytes you give it. The only things this command adds
//! are the credential (per the provider's `auth` kind) and the provider's own static
//! `headers`.
//!
//! # Binary bodies
//!
//! A body is bytes, not text: `--body-file` reads the file with no UTF-8 decode, so a
//! safetensors weight file or a multipart upload can be sent whole. Build the multipart
//! body yourself and pass it with `--body-file` plus an explicit
//! `--header "content-type: multipart/form-data; boundary=..."`; the caller's
//! Content-Type always beats the JSON default (see net::default_content_type).
//!
//! # Where the body comes from
//!
//! `--body` takes inline text, `--body-file` reads a file, and `--body-stdin` reads until EOF.
//! They are mutually exclusive. Reading from a file rather than the command line matters for the
//! same reason `--secret-stdin` does: a body on the command line is visible to `ps` and ends up
//! in your shell history.
//!
//! # Exit status
//!
//! Non-zero when the upstream did not answer 2xx, so this composes in a script. The response
//! status, headers and body are printed either way — a 4xx body is usually the answer you were
//! looking for.

use bytes::Bytes;
use clap::Subcommand;
use http::Method;
use mr_core::dialect::AuthKind;
use mr_core::model::Provider;

use crate::output::{require_provider, CliError, Table};
use crate::provider::net;
use crate::Ctx;

#[derive(Subcommand, Debug)]
pub enum RawCmd {
    /// Send one custom request.
    Send(SendArgs),
}

#[derive(clap::Args, Debug)]
pub struct SendArgs {
    /// Provider id whose base_url and credential are used.
    pub provider: String,
    /// HTTP method: GET, POST, PUT, PATCH, DELETE, ...
    #[arg(long, value_name = "METHOD", default_value = "POST")]
    pub method: String,
    /// Path appended to the provider base_url (`/v1/loras`), or an absolute http(s) URL
    /// used verbatim. A leading `/` is joined, not replaced: base_url's own version path is kept.
    pub path: String,
    /// Repeatable extra request header: `--header "name: value"`.
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub header: Vec<String>,
    /// Request body as inline text.
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
    /// Read the request body from a file (raw bytes; any file type).
    #[arg(long = "body-file", value_name = "PATH", conflicts_with = "body")]
    pub body_file: Option<String>,
    /// Read the request body from stdin until EOF (paste, then Ctrl-D).
    #[arg(long = "body-stdin", conflicts_with_all = ["body", "body_file"])]
    pub body_stdin: bool,
    /// Cap on the response body in bytes (default 1 MiB). A response larger than this is
    /// truncated with a marker rather than buffered whole.
    #[arg(long = "max-body", value_name = "BYTES")]
    pub max_body: Option<usize>,
    /// Overall timeout in milliseconds.
    #[arg(long = "timeout-ms", value_name = "MS", default_value_t = 60_000)]
    pub timeout_ms: u64,
}

/// Default response cap: large enough for any real API answer, small enough that a streaming
/// endpoint cannot exhaust memory.
const DEFAULT_MAX_BODY: usize = 1024 * 1024;

/// Parse a `NAME: VALUE` header argument the same way `provider add --header` does.
fn parse_header(raw: &str) -> Result<(String, String), CliError> {
    let (name, value) = raw
        .split_once(':')
        .ok_or_else(|| CliError::validation(format!("header `{raw}` is not `NAME: VALUE`")))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(CliError::validation("header name is empty"));
    }
    Ok((name.to_owned(), value.trim().to_owned()))
}

/// Resolve the request body from the three mutually exclusive sources.
///
/// Returns `Ok(None)` when no body flag was given, which means the request has no body at all —
/// not an empty one. A GET built from `--body-file` that contains whitespace is still a body and
/// is sent as one, so an operator can see what the upstream made of it.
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

/// Join a request path onto the provider base URL.
///
/// Absolute URLs are returned unchanged so a provider whose real API lives on a different path
/// than `base_url` (a control plane on `api.example.com` while inference is elsewhere) is
/// reachable without editing the provider. A relative path is appended, so `base_url`'s own
/// version segment is preserved: `/v1` + `/loras` is `/v1/loras`, not `/loras`.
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

/// Attach the provider's static headers, the credential, and whatever the operator passed.
///
/// Order matters: static provider headers first, then the credential, then `--header` last, so
/// an operator can override a provider-wide default (a `Content-Type` the provider sets that a
/// vendor endpoint rejects) without editing the provider. A `--header` that repeats the
/// credential name deliberately wins — the operator asked for that value by name.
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

/// A query-param credential rides in the URL rather than a header.
fn apply_query_credential(url: &mut String, p: &Provider, secret: &str) {
    if let AuthKind::QueryParam { param } = &p.auth {
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push(sep);
        url.push_str(param);
        url.push('=');
        url.push_str(&net::url_encode(secret));
    }
}

/// Run `mr raw`.
pub async fn run(cmd: RawCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        RawCmd::Send(a) => send(ctx, a).await,
    }
}

async fn send(ctx: &Ctx, a: SendArgs) -> Result<(), CliError> {
    let cfg = ctx.load()?;
    let p = require_provider(&cfg, &a.provider)?.clone();
    let secret = crate::provider::credential(ctx, &p)?;
    let body = resolve_body(a.body.as_deref(), a.body_file.as_deref(), a.body_stdin)?;

    let method = a
        .method
        .parse::<Method>()
        .map_err(|_| CliError::validation(format!("`{}` is not an HTTP method", a.method)))?;

    let mut url = resolve_url(&p.base_url, &a.path);
    apply_query_credential(&mut url, &p, &secret);

    let extra: Vec<(String, String)> = a
        .header
        .iter()
        .map(|h| parse_header(h))
        .collect::<Result<_, _>>()?;
    let headers = build_headers(&p, &secret, &extra)?;

    let max_body = a.max_body.unwrap_or(DEFAULT_MAX_BODY);
    let timeout = std::time::Duration::from_millis(a.timeout_ms.max(1));
    let client = net::client();
    let reply = net::request_bounded(
        &client,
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
        // A non-2xx is a failed *request*, not a failed command: the body is the answer.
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
        println!("{}", reply.body);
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

    fn provider_with(base: &str, auth: AuthKind) -> Provider {
        let mut p = Provider::new("p", mr_core::dialect::Dialect::OpenAi, base);
        p.auth = auth;
        p
    }

    /// A relative path is appended, so the base URL's own version segment survives. This is the
    /// whole reason `mr raw` exists over hand-written curl: `base_url` already knows where the
    /// API lives, and a caller who types `/loras` must not silently drop `/v1`.
    #[test]
    fn a_relative_path_keeps_the_base_url_version_segment() {
        assert_eq!(
            resolve_url("https://api.sailresearch.com/v1", "/loras"),
            "https://api.sailresearch.com/v1/loras"
        );
        assert_eq!(
            resolve_url("https://api.sailresearch.com/v1/", "loras"),
            "https://api.sailresearch.com/v1/loras"
        );
        assert_eq!(
            resolve_url("http://127.0.0.1:8000/v1", "chat/completions"),
            "http://127.0.0.1:8000/v1/chat/completions"
        );
    }

    /// An absolute URL is used verbatim, so a provider whose control plane lives on another path
    /// (or host) is reachable without editing the provider.
    #[test]
    fn an_absolute_url_is_used_verbatim() {
        let base = "https://api.example.com/v1";
        assert_eq!(
            resolve_url(base, "https://other.example.org/v2/things"),
            "https://other.example.org/v2/things"
        );
        assert_eq!(
            resolve_url(base, "http://127.0.0.1:9/x"),
            "http://127.0.0.1:9/x"
        );
    }

    /// The credential is attached by the provider's own auth kind, and static provider headers
    /// ride along. The operator never types a secret.
    #[test]
    fn the_credential_and_static_headers_are_attached() {
        let mut p = provider_with("https://x/v1", AuthKind::Bearer);
        p.headers
            .insert("anthropic-version".into(), "2023-06-01".into());
        let headers = build_headers(&p, "sk-secret", &[]).unwrap();
        assert!(headers.contains(&("authorization".to_owned(), "Bearer sk-secret".to_owned())));
        assert!(headers.contains(&("anthropic-version".to_owned(), "2023-06-01".to_owned())));
    }

    /// `--header` wins over both the provider default and the credential header, because the
    /// operator named it explicitly. Without this, an endpoint that rejects a provider-wide
    /// `Content-Type` would be unreachable.
    #[test]
    fn an_explicit_header_overrides_a_provider_default() {
        let mut p = provider_with("https://x/v1", AuthKind::Bearer);
        p.headers
            .insert("content-type".into(), "application/json".into());
        let extra = vec![("Content-Type".to_owned(), "application/cbor".to_owned())];
        let headers = build_headers(&p, "sk", &extra).unwrap();
        let types: Vec<&str> = headers
            .iter()
            .filter(|(n, _)| n == "content-type")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            types,
            vec!["application/cbor"],
            "exactly one content-type, the override"
        );
    }

    /// The header form is `NAME: VALUE`; a bare token is a usage error, not a header with an
    /// empty value.
    #[test]
    fn a_header_without_a_value_is_refused() {
        assert!(parse_header("X-Thing: 1").is_ok());
        let err = parse_header("X-Thing").unwrap_err();
        assert!(err.to_string().contains("NAME: VALUE"), "{err}");
        assert!(parse_header(": 1").is_err());
    }

    /// Exactly one body source, and "none given" stays "no body" rather than an empty one.
    #[test]
    fn body_sources_are_mutually_exclusive() {
        assert_eq!(resolve_body(None, None, false).unwrap(), None);
        assert_eq!(
            resolve_body(Some("{\"a\":1}"), None, false).unwrap(),
            Some("{\"a\":1}".into())
        );
        assert!(resolve_body(Some("a"), Some("f"), false).is_err());
        assert!(resolve_body(Some("a"), None, true).is_err());
        assert!(resolve_body(None, Some("f"), true).is_err());
    }

    /// `--body-file` reads the file rather than the operator retyping it, which is what keeps a
    /// long JSON body out of shell history.
    #[test]
    fn a_body_file_is_read_verbatim() {
        // mr-cli has no tempfile dependency; a unique directory under the system temp dir is
        // the pattern the other test modules in this crate use.
        let dir = std::env::temp_dir().join(format!("mr-raw-body-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("body.json");
        std::fs::write(&path, "{\"name\":\"lora-test\"}").unwrap();
        let got = resolve_body(None, Some(path.to_str().unwrap()), false).unwrap();
        assert_eq!(got, Some(br##"{"name":"lora-test"}"##.to_vec()));

        let missing = dir.join("nope.json");
        assert!(resolve_body(None, Some(missing.to_str().unwrap()), false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A query-param credential (Google-style) rides in the URL, so it must never be printed in
    /// full — the same redaction `provider test` applies.
    #[test]
    fn a_query_credential_is_redacted_from_the_shown_url() {
        let p = provider_with(
            "https://x/v1",
            AuthKind::QueryParam {
                param: "key".into(),
            },
        );
        let secret = "sk-abcdef123456";
        let mut url = resolve_url(&p.base_url, "/loras");
        apply_query_credential(&mut url, &p, secret);
        assert!(url.contains("key=sk-abcdef123456"));
        let shown = net::shown(&url);
        assert_eq!(shown, "https://x/v1/loras");
        assert!(!shown.contains(secret));
    }

    /// Header names are compared case-insensitively, because HTTP says they are. A provider that
    /// spells it `Authorization` must still be overridden by `--header "authorization: ..."`.
    #[test]
    fn header_names_compare_case_insensitively() {
        let p = provider_with("https://x/v1", AuthKind::Bearer);
        let extra = vec![("AUTHORIZATION".to_owned(), "Bearer other".to_owned())];
        let headers = build_headers(&p, "sk", &extra).unwrap();
        let auths: Vec<&str> = headers
            .iter()
            .filter(|(n, _)| n == "authorization")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(auths, vec!["Bearer other"]);
    }
}
