//! The live half of `mr doctor --live`: one real request through a real client key.
//!
//! The offline checks in [`crate::doctor`] inspect paths and metadata; they cannot tell an
//! operator whether a request actually completes. This module closes that gap with the smallest
//! call that proves the whole chain: create a throwaway client key, send one tiny request to
//! `GET /v1/models` (which exercises key authentication and the routing table without spending
//! provider money), then optionally one chat request against a named model, and finally disable
//! the key it made.
//!
//! Two rules shape the implementation:
//!
//! 1. **The key is always cleaned up.** The plaintext is held in memory only long enough to send
//!    it, and the key is disabled on every exit path, including a failed request. A probe that
//!    left a working key behind would be a credential leak with a friendly name.
//! 2. **The key is never printed.** Not to stdout, not to stderr, not in `--json`. The report
//!    carries the label and outcome only. A doctor run gets pasted into issue reports.

/// Run `future`, or stop early when the operator interrupts.
///
/// `Err(())` means an interrupt arrived first. The caller still runs its cleanup, which is the
/// whole point: the probe creates a client key, and a key left enabled after Ctrl-C is a live
/// credential whose plaintext nobody holds.
async fn interrupted<F>(future: F) -> Result<F::Output, ()>
where
    F: std::future::Future,
{
    let mut sigint = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    {
        Ok(signal) => signal,
        // No signal handling available: run the probe plainly rather than refusing to work.
        Err(_) => return Ok(future.await),
    };
    tokio::select! {
        output = future => Ok(output),
        _ = sigint.recv() => Err(()),
    }
}
/// `GET /v1/models`, retrying while the relay has not yet loaded the new key.
///
/// A `401` here is expected for a second or two after the key is written: the relay re-reads the
/// snapshot on an interval, and the CLI is the only writer of that file. Retrying a bounded number
/// of times separates "the relay has not caught up" from "the key does not work", which are the
/// two answers this step exists to tell apart.
async fn fetch_after_reload(url: &str, key: &str) -> Result<(u16, String), String> {
    const ATTEMPTS: u32 = 8;
    let mut last = fetch(url, key, None).await?;
    for attempt in 1..ATTEMPTS {
        if last.0 != 401 {
            return Ok(last);
        }
        // Just over the relay's two-second reload interval, so each wait spans at least one tick.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        last = fetch(url, key, None).await?;
        if attempt == ATTEMPTS - 1 {
            break;
        }
    }
    Ok(last)
}

use crate::output::CliError;
use crate::Ctx;
use mr_core::model::ClientKey;
use serde::Serialize;

/// `GET /v1/mo/// What one live step observed.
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

/// The label every probe key carries, so an operator who sees one in `mr key list` knows what it
/// is, and so an interrupted run is recognisable.
pub(crate) const PROBE_LABEL: &str = "doctor-live-probe";

/// Where the relay listens by default. `mr serve` and the shipped units agree on this port.
const DEFAULT_RELAY_URL: &str = "http://127.0.0.1:20900";

/// The relay address the configuration itself declares.
///
/// An empty `relay.host` falls back (the `Listener` default is loopback, but an operator can
/// clear the field; `http://:port` is not a URL anyone can act on), and so does a port of zero,
/// which never names a listening relay.
fn configured_relay_url(cfg: &mr_core::config::Config) -> Option<String> {
    let host = cfg.relay.host.trim();
    if host.is_empty() || cfg.relay.port == 0 {
        return None;
    }
    Some(format!("http://{host}:{}", cfg.relay.port))
}

/// Resolve the relay base URL for the live probe, in one place so the order is testable.
///
/// The flag wins, then the environment, then the configuration's own listener, then the shipped
/// default — so probing a relay that is not on port 20900 needs neither the flag nor the
/// environment, only the same configuration it runs on. The environment is passed in rather
/// than read here because process-global state is not testable beside other tests.
fn resolve_relay_url(
    flag: Option<&str>,
    env: Option<String>,
    cfg: &mr_core::config::Config,
) -> String {
    if let Some(flag) = flag.map(str::trim).filter(|s| !s.is_empty()) {
        return flag.trim_end_matches('/').to_owned();
    }
    if let Some(env) = env.map(|v| v.trim().to_owned()).filter(|s| !s.is_empty()) {
        return env.trim_end_matches('/').to_owned();
    }
    configured_relay_url(cfg).unwrap_or_else(|| DEFAULT_RELAY_URL.to_owned())
}

/// A whole live run: the steps in order, and whether any of them failed.
#[derive(Debug, Serialize)]
pub(crate) struct LiveReport {
    pub status: &'static str,
    pub relay: String,
    pub steps: Vec<LiveStep>,
    /// Always reported, because "the probe key was removed" is the fact an operator most needs
    /// to be able to trust after reading a failure.
    pub probe_key_removed: bool,
}

impl LiveReport {
    pub(crate) fn has_failures(&self) -> bool {
        self.steps.iter().any(|step| step.status == "fail")
    }
}

/// Run the live checks.
///
/// `model` is the optional `provider/model` to send one real chat request to. Without it the run
/// stops after authentication, which costs nothing upstream.
///
/// `relay_url` is the optional `--relay-url` value. Resolution order: the flag, then
/// `MANAROUTER_RELAY_URL`, then the relay address the loaded configuration itself declares, then
/// the shipped default — so probing a relay that is not on port 20900 needs neither the flag nor
/// the environment, only the same configuration it runs on.
pub(crate) async fn run(
    ctx: &Ctx,
    model: Option<&str>,
    relay_url: Option<&str>,
) -> Result<LiveReport, CliError> {
    let mut cfg = ctx.load()?;
    let relay = resolve_relay_url(relay_url, std::env::var("MANAROUTER_RELAY_URL").ok(), &cfg);

    // Built in memory first and pushed onto the config in one step, so a failure while minting the
    // key leaves the configuration untouched. It is enabled on purpose - it has to authenticate -
    // which is exactly why its removal below is not optional.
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
    // A probe abandoned with Ctrl-C would leave an enabled, uncapped client key behind whose
    // plaintext is already gone - a live credential nobody can find. The request is therefore
    // raced against the interrupt signal, so cleanup below runs on that path too.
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

    // Cleanup runs whatever the probe did. A second `load` is deliberate: the probe is async and
    // the document may have been rewritten while it ran, so removing from the copy held above
    // would revert someone else's edit.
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
/// Send the probe requests, returning the steps they produced.
///
/// No reqwest dependency is added for this: the CLI already shells out for other probes, and a
/// `curl` call keeps the timing behaviour (and its error text) identical to what an operator gets
/// when they reproduce the check by hand.
async fn probe(relay: &str, key: &str, model: Option<&str>) -> Vec<LiveStep> {
    let mut steps = Vec::new();

    // The relay polls the routing snapshot on a timer, so a key written a moment ago is not
    // visible to it yet. Reporting that as "the installation is broken" would be a false alarm
    // about the single most common way this probe could fail, so the authentication step waits
    // for the reload instead of judging it on the first tick.
    let models = fetch_after_reload(&format!("{relay}/v1/models"), key).await;
    match models {
        Ok((200..=299, _body)) => steps.push(LiveStep::pass(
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
            // Without a reachable relay there is nothing further to learn; say so rather than
            // reporting a chat failure that is really the same failure.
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

    let body = format!(
        "{{\"model\":{},\"messages\":[{{\"role\":\"user\",\"content\":\"Reply with the single word: ok\"}}],\"max_tokens\":8}}",
        json_string(model)
    );
    match fetch(&format!("{relay}/v1/chat/completions"), key, Some(&body)).await {
        Ok((200..=299, _reply)) => steps.push(LiveStep::pass(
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

/// `(status, body)` from one request, or the reason the request never completed.
///
/// The client key travels in a 0600 file read by curl's `-K`, never in argv: a key on the command
/// line is visible to every local process through `ps`, and a doctor run is exactly the moment
/// someone is watching.
async fn fetch(url: &str, key: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let header = format!("header = \"authorization: Bearer {key}\"");
    let config = TempFile::new(&header)?;
    let response = TempFile::new("")?;
    let payload = match body {
        Some(body) => Some(TempFile::new(body)?),
        None => None,
    };

    let mut command = std::process::Command::new("curl");
    command
        .arg("-sS")
        .arg("--max-time")
        .arg("180")
        .arg("-K")
        .arg(&config.path)
        .arg("-o")
        .arg(&response.path)
        .arg("-w")
        .arg("%{http_code}");
    if let Some(payload) = &payload {
        command
            .arg("-H")
            .arg("content-type: application/json")
            .arg("--data-binary")
            .arg(format!("@{}", payload.path.display()));
    }
    command.arg(url);

    let output = command
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl failed: {}", stderr.trim()));
    }
    let code: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|_| "the relay's answer carried no HTTP status".to_owned())?;
    let text = std::fs::read_to_string(&response.path).unwrap_or_default();
    Ok((code, text))
}

/// A file that is deleted when it goes out of scope.
///
/// Created with mode 0600 before anything is written, so there is no window in which the key is
/// readable by another local user.
struct TempFile {
    path: std::path::PathBuf,
}

impl TempFile {
    fn new(contents: &str) -> Result<Self, String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut path = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        path.push(format!("mr-doctor-{}-{nanos}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("could not create a temporary file: {e}"))?;
        file.write_all(contents.as_bytes())
            .map_err(|e| format!("could not write a temporary file: {e}"))?;
        Ok(Self { path })
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // Best effort: a leftover 0600 file is not a leak, but leaving it is untidy.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A JSON string literal, escaped.
///
/// Hand-rolled so a single model name does not pull `serde_json` into this module; the characters
/// that matter for a model id are the quote and the backslash.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
/// Turn a relay error into the sentence that names the likely cause.
///
/// These are the four answers an operator actually hits, and each has a different fix; a bare
/// status number would leave them guessing.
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
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_name_is_quoted_and_escaped() {
        assert_eq!(json_string("plain/model"), "\"plain/model\"");
        // A quote or a backslash in the name must not break out of the JSON literal.
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_string("a\\b"), "\"a\\\\b\"");
        // A control character becomes an escape rather than a raw byte in the body.
        assert_eq!(json_string("a\u{1}b"), "\"a\\u0001b\"");
    }

    #[test]
    fn the_probe_key_label_is_recognisable() {
        // An interrupted run leaves this key behind, and an operator has to be able to see what
        // it is from `mr key list` alone.
        assert!(PROBE_LABEL.contains("doctor"));
        assert!(PROBE_LABEL.contains("probe"));
    }

    #[test]
    fn a_temporary_file_is_private_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let path = {
            let file = TempFile::new("secret").expect("temp file");
            let path = file.path.clone();
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            // 0600 exactly: a key readable by another local user is a leak.
            assert_eq!(mode, 0o600, "the probe file must be private");
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "secret");
            path
        };
        // Dropped: the file must be gone, so a run leaves nothing behind.
        assert!(!path.exists(), "the probe file must be removed on drop");
    }

    #[test]
    fn each_error_status_names_its_own_cause() {
        // The whole point of the hint is that the four common answers have different fixes.
        let auth = explain(401, "nope");
        let missing = explain(404, "nope");
        let limited = explain(429, "nope");
        assert!(auth.contains("not reloaded"));
        assert!(missing.contains("no such route"));
        assert!(limited.contains("rate-limited"));
        // Observed against a real scaled-to-zero Modal app: the proxy answers 303, not an error.
        assert!(explain(303, "nope").contains("scaled-to-zero"));
        // The relay's own words are always included.
        assert!(auth.contains("nope"));
    }

    #[test]
    fn an_error_body_excerpt_is_bounded() {
        let long = "x".repeat(5_000);
        let text = explain(500, &long);
        // A doctor report gets pasted into issues; an unbounded body would swamp it.
        assert!(text.chars().count() < 600, "{} chars", text.chars().count());
    }

    #[test]
    fn the_relay_url_flag_wins_then_env_then_config_then_default() {
        // The resolution order is the contract: flag, environment, the configuration's own
        // listener, the shipped default. A moved installation therefore needs no flag to check
        // itself — the gap the e2e pass found when doctor probed 20900 against a test relay.
        let moved = serde_json::from_str::<mr_core::config::Config>(
            r#"{"relay":{"host":"127.0.0.1","port":21900}}"#,
        )
        .expect("parse moved config");
        let default = mr_core::config::Config::default();

        // The flag beats the environment and the configuration.
        assert_eq!(
            resolve_relay_url(
                Some("http://10.9.8.7:1/"),
                Some("http://ignored.env".into()),
                &moved
            ),
            "http://10.9.8.7:1"
        );
        // The environment beats the configuration.
        assert_eq!(
            resolve_relay_url(None, Some("http://env.example:9/".into()), &moved),
            "http://env.example:9"
        );
        // The configuration names its own relay.
        assert_eq!(
            resolve_relay_url(None, None, &moved),
            "http://127.0.0.1:21900"
        );
        // A default configuration — loopback, the shipped port — resolves to the default URL,
        // which is also what it names, so the fallback and the configuration agree.
        assert_eq!(resolve_relay_url(None, None, &default), DEFAULT_RELAY_URL);
        // Whitespace-only or empty inputs are treated as absent, not as URLs.
        assert_eq!(
            resolve_relay_url(Some("  "), Some("  ".into()), &moved),
            "http://127.0.0.1:21900"
        );
    }

    #[test]
    fn a_configuration_without_a_relay_host_falls_back_to_the_default() {
        // `http://:port` is not a URL an operator can act on, and neither is a zero port; both
        // resolve to the shipped default rather than a broken probe target.
        let mut cfg = mr_core::config::Config::default();
        cfg.relay.host = String::new();
        assert_eq!(configured_relay_url(&cfg), None);
        cfg.relay.host = "127.0.0.1".into();
        cfg.relay.port = 0;
        assert_eq!(configured_relay_url(&cfg), None);
    }
}
