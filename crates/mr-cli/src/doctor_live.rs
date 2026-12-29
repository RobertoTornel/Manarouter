use std::time::Duration;

use bytes::Bytes;
use http::Method;
use mr_core::model::ClientKey;
use serde::Serialize;
use serde_json::json;

use crate::output::{resolve_relay_url, CliError};
use crate::provider::net;
use crate::Ctx;

pub(crate) const PROBE_LABEL: &str = "doctor-live-probe";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_PROBE_BODY: usize = 64 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct LiveStep {
    pub name: &'static str,
    pub status: &'static str,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl LiveStep {
    fn pass(name: &'static str, summary: impl Into<String>) -> Self {
        Self {
            name,
            status: "pass",
            summary: summary.into(),
            detail: None,
        }
    }

    fn fail(name: &'static str, summary: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: "fail",
            summary: summary.into(),
            detail: Some(detail.into()),
        }
    }

    fn skip(name: &'static str, summary: impl Into<String>) -> Self {
        Self {
            name,
            status: "skip",
            summary: summary.into(),
            detail: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct LiveReport {
    pub status: &'static str,
    pub relay: String,
    pub steps: Vec<LiveStep>,
    pub probe_key_removed: bool,
}

impl LiveReport {
    pub(crate) fn has_failures(&self) -> bool {
        self.steps.iter().any(|step| step.status == "fail")
    }
}

async fn interrupted<F>(future: F) -> Result<F::Output, ()>
where
    F: std::future::Future,
{
    let mut sigint = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    {
        Ok(signal) => signal,
        Err(_) => return Ok(future.await),
    };
    tokio::select! {
        output = future => Ok(output),
        _ = sigint.recv() => Err(()),
    }
}

async fn fetch(url: &str, key: &str, body: Option<String>) -> Result<(u16, String), String> {
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let headers = vec![("authorization".to_owned(), format!("Bearer {key}"))];
    let reply = net::request_bounded(
        net::client(),
        method,
        url,
        &headers,
        body.map(Bytes::from),
        REQUEST_TIMEOUT,
        MAX_PROBE_BODY,
    )
    .await
    .map_err(|e| e.message)?;
    Ok((reply.status.as_u16(), reply.body))
}

async fn fetch_after_reload(url: &str, key: &str) -> Result<(u16, String), String> {
    const ATTEMPTS: u32 = 8;
    let mut last = fetch(url, key, None).await?;
    for attempt in 1..ATTEMPTS {
        if last.0 != 401 {
            return Ok(last);
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        last = fetch(url, key, None).await?;
        if attempt == ATTEMPTS - 1 {
            break;
        }
    }
    Ok(last)
}

pub(crate) async fn run(
    ctx: &Ctx,
    model: Option<&str>,
    relay_url: Option<&str>,
) -> Result<LiveReport, CliError> {
    let mut cfg = ctx.load()?;
    let relay = resolve_relay_url(relay_url, std::env::var("MANAROUTER_RELAY_URL").ok(), &cfg);

    let plaintext = crate::key::generate_client_key();
    let key = ClientKey {
        id: mr_core::ids::ClientKeyId::generate(),
        label: PROBE_LABEL.to_owned(),
        owner: None,
        key_hash: crate::key::sha256_hex(&plaintext),
        prefix: Some(plaintext.chars().take(7).collect()),
        enabled: true,
        allow_models: Vec::new(),
        allow_routes: Vec::new(),
        allow_combos: Vec::new(),
        limit_requests: 0,
        limits: Default::default(),
        note: Some("created by `mr doctor --live`; safe to remove".to_owned()),
    };
    let key_id = key.id.clone();
    cfg.client_keys.push(key);
    ctx.save(&cfg)?;

    let mut steps = Vec::new();
    let outcome = match interrupted(probe(&relay, &plaintext, model)).await {
        Ok(steps) => steps,
        Err(()) => {
            steps.push(LiveStep::fail(
                "live",
                "the live check was interrupted",
                "the probe key is still removed below; nothing was left enabled",
            ));
            Vec::new()
        }
    };

    let removed = match ctx.load() {
        Ok(mut latest) => {
            let before = latest.client_keys.len();
            latest.client_keys.retain(|k| k.id != key_id);
            let dropped = latest.client_keys.len() != before;
            match ctx.save(&latest) {
                Ok(_) => dropped,
                Err(e) => {
                    steps.push(LiveStep::fail(
                        "probe-key-cleanup",
                        "the probe key could not be removed",
                        format!("remove it by hand with `mr key remove {key_id}`: {e}"),
                    ));
                    false
                }
            }
        }
        Err(e) => {
            steps.push(LiveStep::fail(
                "probe-key-cleanup",
                "the probe key could not be removed",
                format!("remove it by hand with `mr key remove {key_id}`: {e}"),
            ));
            false
        }
    };
    steps.extend(outcome);

    let status = if steps.iter().any(|s| s.status == "fail") {
        "fail"
    } else {
        "pass"
    };
    Ok(LiveReport {
        status,
        relay,
        steps,
        probe_key_removed: removed,
    })
}

async fn probe(relay: &str, key: &str, model: Option<&str>) -> Vec<LiveStep> {
    let mut steps = Vec::new();

    match fetch_after_reload(&format!("{relay}/v1/models"), key).await {
        Ok((200..=299, _)) => steps.push(LiveStep::pass(
            "authentication",
            "a freshly created client key is accepted by the relay",
        )),
        Ok((status, body)) => steps.push(LiveStep::fail(
            "authentication",
            format!("the relay answered HTTP {status} to `GET /v1/models`"),
            explain(status, &body),
        )),
        Err(e) => {
            steps.push(LiveStep::fail(
                "authentication",
                "the relay could not be reached",
                format!("{e}. Is `manarouter-relay` running and listening on {relay}?"),
            ));
            steps.push(LiveStep::skip("model", "skipped: the relay is unreachable"));
            return steps;
        }
    }

    let Some(model) = model else {
        steps.push(LiveStep::skip(
            "model",
            "no model named; pass `--live <provider/model>` to send a real request",
        ));
        return steps;
    };

    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Reply with the single word: ok"}],
        "max_tokens": 8,
    })
    .to_string();
    match fetch(&format!("{relay}/v1/chat/completions"), key, Some(body)).await {
        Ok((200..=299, _)) => steps.push(LiveStep::pass(
            "model",
            format!("`{model}` answered a real completion"),
        )),
        Ok((status, reply)) => steps.push(LiveStep::fail(
            "model",
            format!("`{model}` answered HTTP {status}"),
            explain(status, &reply),
        )),
        Err(e) => steps.push(LiveStep::fail(
            "model",
            format!("the request to `{model}` did not complete"),
            e,
        )),
    }
    steps
}

fn explain(status: u16, body: &str) -> String {
    let excerpt: String = body.trim().chars().take(300).collect();
    let hint = match status {
        401 => "the relay rejected the key it was just given, which means the running relay has not reloaded the snapshot yet; wait a moment and retry",
        404 => "no such route: check the model name against `mr models list`, or the provider may be disabled",
        429 => "every account for that route is rate-limited or cooling down",
        303 => "the Modal proxy redirected instead of answering, which is what a scaled-to-zero app returns while its container boots; retry once it is warm or raise the deployment's startup budget",
        502..=504 => "the upstream answered badly; the conductor's log has the upstream's own words",
        _ => "see the relay journal for the upstream's own words",
    };
    format!("{hint}. The relay said: {excerpt}")
}
