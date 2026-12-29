use std::time::Duration;

use bytes::Bytes;
use clap::Subcommand;
use serde_json::{json, Value};

use crate::output::{resolve_relay_url, say, CliError, Exit};
use crate::provider::net;
use crate::Ctx;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Subcommand, Debug)]
pub enum JobsCmd {
    #[command(about = "Submit a custom containerized job to a rental GPU (or the demo simulator).")]
    Submit {
        #[arg(long, help = "Job backend: demo (local simulator, no cost) or vast (Vast.ai rental).")]
        backend: String,
        #[arg(long, help = "Container image to run, e.g. python:3.12-slim.")]
        image: String,
        #[arg(
            long,
            value_name = "ARG",
            help = "Command to run inside the container (repeatable; one quoted string splits on spaces)."
        )]
        command: Vec<String>,
        #[arg(long = "env", value_name = "NAME=VALUE", help = "Environment variables as NAME=VALUE (repeatable).")]
        env: Vec<String>,
        #[arg(long, help = "GPU model to request (e.g. RTX4090); backend-dependent.")]
        gpu: Option<String>,
        #[arg(long, default_value_t = 1, help = "How many GPUs (1-8).")]
        gpu_count: u32,
        #[arg(long, default_value_t = 16, help = "Disk to request, in GB.")]
        disk_gb: u32,
        #[arg(long, default_value_t = 3600, help = "Kill the job after this many seconds.")]
        max_seconds: u64,
        #[arg(long, value_name = "FILE", help = "Read the job body from a JSON file instead of flags.")]
        body: Option<String>,
    },
    #[command(about = "List jobs, newest first.")]
    List {
        #[arg(long, default_value_t = 20, help = "How many to show.")]
        limit: usize,
        #[arg(long, help = "Only jobs submitted after this job id (cursor from a previous page).")]
        after: Option<String>,
    },
    #[command(about = "Show one job: status, logs, artifacts.")]
    Show { id: String },
    #[command(about = "Cancel a queued or running job.")]
    Cancel { id: String },
    #[command(about = "Poll a job until it reaches a terminal state, then print the final view.")]
    Wait {
        id: String,
        #[arg(
            long,
            default_value = "10m",
            help = "Give up after this long (30s, 10m, 1h...); the job itself keeps running."
        )]
        timeout: String,
    },
}

pub async fn run(cmd: JobsCmd, ctx: &Ctx) -> Result<(), CliError> {
    match cmd {
        JobsCmd::Submit {
            backend,
            image,
            command,
            env,
            gpu,
            gpu_count,
            disk_gb,
            max_seconds,
            body,
        } => {
            let payload = build_body(
                backend.as_str(),
                image.as_str(),
                &command,
                &env,
                gpu.as_deref(),
                gpu_count,
                disk_gb,
                max_seconds,
                body.as_deref(),
            )?;
            let view = request(ctx, "POST", "/v1/jobs", Some(&payload)).await?;
            report(ctx, &view);
            Ok(())
        }
        JobsCmd::List { limit, after } => {
            let mut path = format!("/v1/jobs?limit={limit}");
            if let Some(after) = after {
                path.push_str(&format!("&after={}", net::url_encode(after.as_str())));
            }
            let view = request(ctx, "GET", &path, None).await?;
            report(ctx, &view);
            Ok(())
        }
        JobsCmd::Show { id } => {
            let view = request(ctx, "GET", &format!("/v1/jobs/{id}"), None).await?;
            report(ctx, &view);
            Ok(())
        }
        JobsCmd::Cancel { id } => {
            let view = request(ctx, "POST", &format!("/v1/jobs/{id}/cancel"), None).await?;
            report(ctx, &view);
            Ok(())
        }
        JobsCmd::Wait { id, timeout } => wait(ctx, id.as_str(), timeout.as_str()).await,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_body(
    backend: &str,
    image: &str,
    command: &[String],
    env: &[String],
    gpu: Option<&str>,
    gpu_count: u32,
    disk_gb: u32,
    max_seconds: u64,
    body_file: Option<&str>,
) -> Result<String, CliError> {
    if let Some(path) = body_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| CliError::failure(format!("cannot read {path}: {e}")))?;
        serde_json::from_str::<Value>(&text)
            .map_err(|e| CliError::usage(format!("{path} is not valid JSON: {e}")))?;
        return Ok(text);
    }
    let mut cmd: Vec<String> = command.to_vec();
    if cmd.len() == 1 && cmd[0].contains(' ') {
        cmd = cmd[0].split_whitespace().map(str::to_owned).collect();
    }
    let mut object = json!({
        "backend": backend,
        "image": image,
        "command": cmd,
    });
    if !env.is_empty() {
        let mut map = serde_json::Map::new();
        for entry in env {
            let Some((name, value)) = entry.split_once('=') else {
                return Err(CliError::usage(format!(
                    "--env expects NAME=VALUE, got `{entry}`"
                )));
            };
            map.insert(name.to_owned(), Value::String(value.to_owned()));
        }
        object["env"] = Value::Object(map);
    }
    if let Some(gpu) = gpu {
        object["gpu"] = Value::String(gpu.to_owned());
    }
    object["gpu_count"] = json!(gpu_count);
    object["disk_gb"] = json!(disk_gb);
    object["max_seconds"] = json!(max_seconds);
    Ok(object.to_string())
}

fn terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled")
}

async fn wait(ctx: &Ctx, id: &str, timeout: &str) -> Result<(), CliError> {
    let budget = humantime::parse_duration(timeout)
        .map_err(|_| CliError::usage(format!("--timeout is not a duration: {timeout}")))?;
    let started = std::time::Instant::now();
    loop {
        let view = request(ctx, "GET", &format!("/v1/jobs/{id}"), None).await?;
        let status = view
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        if terminal(&status) {
            report(ctx, &view);
            if status == "succeeded" {
                return Ok(());
            }
            return Err(CliError {
                exit: Exit::Failure,
                message: format!("job {id} ended `{status}`"),
                details: Vec::new(),
            });
        }
        if started.elapsed() >= budget {
            return Err(CliError::failure(format!(
                "job {id} is still `{status}` after {timeout}"
            )));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn client_key() -> Result<String, CliError> {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key.clone());
    }
    let key = read_client_key()?;
    Ok(KEY.get_or_init(|| key).clone())
}

fn read_client_key() -> Result<String, CliError> {
    if let Some(key) = std::env::var_os("MR_CLIENT_KEY") {
        let key = key.to_string_lossy().trim().to_owned();
        if !key.is_empty() {
            return Ok(key);
        }
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
        .map_err(|e| CliError::failure(format!("cannot read the client key from stdin: {e}")))?;
    let key = text.trim().to_owned();
    if key.is_empty() {
        return Err(CliError::usage(
            "no client key: set MR_CLIENT_KEY, or pipe one on stdin",
        ));
    }
    Ok(key)
}

async fn request(
    ctx: &Ctx,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<Value, CliError> {
    let cfg = ctx.load()?;
    let base = resolve_relay_url(None, std::env::var("MANAROUTER_RELAY_URL").ok(), &cfg);
    let url = format!("{base}{path}");
    let headers = vec![(
        "authorization".to_owned(),
        format!("Bearer {}", client_key()?),
    )];
    let method = http::Method::from_bytes(method.as_bytes())
        .map_err(|_| CliError::usage(format!("not an HTTP method: {method}")))?;
    let reply = net::request(
        net::client(),
        method,
        &url,
        &headers,
        body.map(|b| Bytes::copy_from_slice(b.as_bytes())),
        REQUEST_TIMEOUT,
    )
    .await?;
    if !reply.status.is_success() {
        let mut e = CliError::failure(format!(
            "relay answered HTTP {} for {path}",
            reply.status.as_u16()
        ));
        let text: String = crate::output::redact_text(&reply.body)
            .chars()
            .take(300)
            .collect();
        if !text.trim().is_empty() {
            e = e.with_detail(text);
        }
        if matches!(reply.status.as_u16(), 401 | 403) {
            e = e.with_detail(
                "the client key was rejected; jobs use the same key that calls a model".to_owned(),
            );
        }
        return Err(e);
    }
    serde_json::from_str(&reply.body)
        .map_err(|e| CliError::failure(format!("the relay's reply for {path} is not JSON: {e}")))
}

fn report(ctx: &Ctx, view: &Value) {
    if ctx.json {
        let _ = crate::output::print_json(view);
        return;
    }
    say(serde_json::to_string_pretty(view).unwrap_or_else(|_| view.to_string()));
}
