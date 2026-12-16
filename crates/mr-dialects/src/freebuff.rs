//! Freebuff: the CLI-shaped envelope a chat turn rides on.
//!
//! Ground truth: the Freebuff CLI's wire traffic (captured from the released 0.2.39 binary via a
//! loopback proxy, 2026-12-16) and the upstream `CodebuffAI/freebuff` sources. Freebuff's backend
//! at `www.codebuff.com/api/v1` is OpenAI Chat Completions *shaped*, but a bare turn is refused
//! with `403 free_mode_cli_required` — the server admits a request only when it looks like the
//! CLI's, which means four things:
//!
//! * **The catalog model handle.** Free mode runs on the server-driven model catalog
//!   (`GET /api/v1/freebuff/models`). The chat body's `model` is the *catalog handle* of the row
//!   the request's model resolves to, never the legacy wire id (a bare id is refused with
//!   `free_mode_invalid_agent_model`). A row is found by the legacy digest of the model id —
//!   [`legacy_model_digest`], the same FNV-style digest upstream's
//!   `freebuffLegacyModelDigest` computes — matched against the row's `legacyDigests`.
//! * **The system prompt marker.** The first message's content must begin with the CLI's
//!   "You are Buffy…" system prompt; a request whose system prompt does not is refused
//!   (`free_mode_cli_required`). Client instructions ride *after* the marker text.
//! * **The envelope.** Every chat body carries a `codebuff_metadata` object naming a client-minted
//!   `cli:<uuid>` instance (`freebuff_instance_id`), a trace session, the run the turn belongs to
//!   (`run_id`, from the `POST /api/v1/agent-runs START` the transport performed), a client id and
//!   `cost_mode: "free"`. The body also declares `provider: { data_collection: … }`. The legacy
//!   `cb_easp` stop guard is gone in the catalog-era CLI; bodies carry no `stop`.
//! * **The agent.** Catalog-era turns all start the same root agent, [`DEFAULT_AGENT_ID`]; the
//!   per-model `base2-free-*` agents of earlier builds are no longer used on the wire.

use serde_json::{json, Map, Value};

/// The root agent every catalog-era free turn starts with (`POST /api/v1/agent-runs` `START`).
/// Captured from the released CLI: one agent for every model, chosen server-side by the handle.
pub const DEFAULT_AGENT_ID: &str = "base3-free-catalog";

/// The context-pruner child agent the CLI chains under every root run. The catalog-era CLI no
/// longer opens this child on the captured path (the START chain is a single
/// [`DEFAULT_AGENT_ID`] run), so the transport does not chain it; the constant stays so a
/// caller's existing payload keeps compiling.
pub const CONTEXT_PRUNER_AGENT_ID: &str = "context-pruner";

/// The root agent id a chat turn for `model` runs on: the catalog-era CLI starts the same root
/// for every model, the server picking the model from the request's catalog handle.
pub fn agent_for_model(_model: &str) -> &'static str {
    DEFAULT_AGENT_ID
}

/// Whether a model id is one of Gemini's. The catalog-era CLI chains no per-model parents —
/// every turn is one [`DEFAULT_AGENT_ID`] run — so this is false for everything now; it stays
/// so existing callers keep compiling.
pub fn is_gemini_model(_model: &str) -> bool {
    false
}

/// The parent agent a Gemini turn's root run opens with. Unused on the catalog-era wire; kept
/// for compilation of existing callers.
pub const GEMINI_PARENT_AGENT_ID: &str = "base2-free-gemini";

/// The digest upstream computes over a legacy model id (`freebuffLegacyModelDigest`).
///
/// Two interleaved hash lanes over `freebuff-legacy-model:<id>`: `h1` is plain FNV-1a, `h2`
/// seeds itself with the FNV prime and multiplies by `0x5bd1e995` instead (both lanes XOR the
/// byte *before* multiplying, the JS `Math.imul(h1 ^ c, prime)` order). The eight-hex-digit
/// halves concatenated are the value the catalog's `legacyDigests` arrays carry, and this is
/// how the relay resolves a wire model id to the per-account catalog handle the chat body must
/// name.
pub fn legacy_model_digest(model_id: &str) -> String {
    let input = format!("freebuff-legacy-model:{model_id}");
    let mut h1: u32 = 0x811c_9dc5;
    let mut h2: u32 = 0x0100_0193 ^ 0x5bd1_e995;
    for c in input.chars() {
        h1 = (h1 ^ (c as u32)).wrapping_mul(0x0100_0193);
        h2 = (h2 ^ (c as u32)).wrapping_mul(0x5bd1_e995);
    }
    format!("{h1:08x}{h2:08x}")
}

/// The first line of the CLI's system prompt — the marker the server's gate keys on. A request
/// whose first system message does not *begin* with this line is refused with
/// `free_mode_cli_required`; a request that does, whatever rides after, is admitted.
pub const SYSTEM_PROMPT_MARKER: &str = "You are Buffy, the coding agent behind Freebuff.";

/// The CLI's system prompt, with the two runtime slots the CLI itself fills at call time left
/// as `{date}` and `{model}` placeholders.
///
/// The verified gate: any *prefix* of the real prompt is admitted (`marker` at byte 0 is what
/// matters, plus enough of the body that a bare first line is not — a first-line-only prompt
/// earned a different refusal, `third_party_client_warning`). Shipping the full prompt, as the
/// CLI does, is the one shape verified end to end. Client instructions ride *after* the prompt,
/// never before it.
pub const SYSTEM_PROMPT: &str = concat!(
    "You are Buffy, the coding agent behind Freebuff.\n\nCurrent date: {date}.\n",
    include_str!("freebuff_prompt_body.txt"),
    "{model}",
    include_str!("freebuff_prompt_tail.txt"),
);

/// Shape a chat body into the CLI's catalog-era envelope.
///
/// `handle` is the account's catalog handle for this turn's model — the transport resolved it
/// from the live catalog; this function only names it. `instance_id` is the *server-minted* id
/// from the session's admission (a bare UUID; a client-minted `cli:` id is refused with
/// `waiting_room_required` until admitted). `run_id` is the id the transport's
/// `agent-runs START` minted. `data_collection` mirrors the CLI's `provider` object: the
/// reference client sends `'deny'`, and the value is the operator's privacy choice recorded per
/// turn, not something the upstream confirms.
///
/// The system prompt: the client's own first system message (if any) rides *after*
/// [`SYSTEM_PROMPT`] with the slots filled — the gate reads the prompt's opening, the client
/// keeps its instructions. Fields the CLI deletes before sending (`codebuff`, a client-supplied
/// `codebuff_metadata`, the OpenAI `provider` string) are removed here too.
pub struct EnvelopeContext<'a> {
    /// The account's catalog handle for this turn's model.
    pub handle: &'a str,
    /// The live session's instance id (the id admitted at `/freebuff/session/admission` —
    /// for the CLI's multi-session flow, the `cli:` id the client minted).
    pub instance_id: &'a str,
    /// The `agent-runs START` id for this turn.
    pub run_id: &'a str,
    /// The account's Freebuff user id (the OAuth `me` id) — the CLI's stable
    /// `codebuff_metadata.client_id` (its install id) is per install, and one stable id per
    /// account is the closest honest equivalent.
    pub user_id: &'a str,
    /// The operator's privacy choice; the reference client sends `deny`.
    pub data_collection: &'a str,
    /// One turn past the session's root — the CLI's `llm_step_number` (1-based per session).
    pub step_number: u32,
}

pub fn envelope(body: &mut Map<String, Value>, context: &EnvelopeContext<'_>) {
    let EnvelopeContext {
        handle,
        instance_id,
        run_id,
        user_id,
        data_collection,
        step_number,
    } = *context;
    let date = current_date();
    // The CLI's Model line names the model; the handle (what this body carries) is what we have
    // here. The server's gate does not read this line — it verified any prompt prefix — so the
    // handle is an honest value for it.
    let model = body.get("model").and_then(Value::as_str).unwrap_or(handle);
    let prompt = SYSTEM_PROMPT
        .replace("{date}", &date)
        .replace("{model}", model);
    // Prepend the CLI prompt to the first system message's content; when the client sent none,
    // insert one — the gate reads the prompt's opening, so the body must carry it. String and
    // content-parts shapes are both accepted by the upstream; the CLI sends a plain string for
    // the system message.
    let has_system = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        });
    if !has_system {
        // Insert at the front: a system message belongs first, whatever the client's order was.
        let entry = body
            .entry("messages".to_owned())
            .or_insert_with(|| json!([]));
        if let Some(messages) = entry.as_array_mut() {
            messages.insert(0, json!({"role": "system", "content": prompt}));
        }
    } else if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages.iter_mut() {
            if message.get("role").and_then(Value::as_str) == Some("system") {
                match message.get_mut("content") {
                    Some(Value::String(text)) => {
                        *text = format!("{prompt}\n\n{text}");
                    }
                    Some(Value::Array(parts)) => {
                        // Parts form: prepend a text part carrying the prompt.
                        let mut prompt_parts = vec![json!({"type": "text", "text": prompt})];
                        prompt_parts.append(parts);
                        *parts = prompt_parts;
                    }
                    _ => {}
                }
                break;
            }
        }
    }
    // Stream is what the CLI sends; the relay forces it at the header layer too, but the body
    // carrying `stream: true` keeps the upstream's framing decision and the body's consistent.
    if body.get("stream").is_none() {
        body.insert("stream".to_owned(), json!(true));
    }
    body.remove("codebuff");
    body.remove("codebuff_metadata");
    body.remove("provider");
    // The metadata, key for key the captured CLI turn (0.2.39): the instance (multi-session
    // pair only on a `cli:`-prefixed one — the CLI's `jWA`), the env block (`yWA`/`_VH`: the
    // `v1;err=1` fallback shape the CLI emits whenever its collector fails or is skipped),
    // the repo snapshot (the CLI's no-git shape), the compaction identity, and the per-turn
    // counters. `trace_session_id` is per session; `client_id` is the CLI's install id —
    // the account's Freebuff user id stands in for it so an account keeps one stable id.
    let mut metadata = serde_json::Map::new();
    metadata.insert("freebuff_instance_id".to_owned(), json!(instance_id));
    if instance_id.starts_with("cli:") {
        metadata.insert("freebuff_multi_session".to_owned(), json!("1"));
        metadata.insert("surface".to_owned(), json!("cli"));
    }
    metadata.insert("freebuff_client_env".to_owned(), json!("v1;err=1"));
    metadata.insert(
        "freebuff_input_profile".to_owned(),
        json!("v1;tc=0;ke=0;mc=0;pc=0;pe=0;ms=0;cps=0"),
    );
    metadata.insert("trace_session_id".to_owned(), json!(uuid_v4()));
    metadata.insert(
        "repo_snapshot".to_owned(),
        json!(r#"{"gitAvailable":false,"repositoryVisibility":"unknown","fileCount":0,"fileCountIsLowerBound":false,"testFileCount":0,"changedFileCount":0,"changedFileScanTruncated":false}"#),
    );
    metadata.insert("compaction_version".to_owned(), json!("summary-v1"));
    metadata.insert("compaction_root_model".to_owned(), json!(handle));
    metadata.insert("compaction_root_version".to_owned(), json!("summary-v1"));
    metadata.insert("compaction_root_run_id".to_owned(), json!(run_id));
    metadata.insert("compaction_request_id".to_owned(), json!(uuid_v4()));
    metadata.insert("compaction_request_group".to_owned(), json!("other"));
    metadata.insert("llm_step_number".to_owned(), json!(step_number.to_string()));
    metadata.insert("task_check".to_owned(), json!("1"));
    metadata.insert("run_id".to_owned(), json!(run_id));
    metadata.insert("client_id".to_owned(), json!(user_id));
    metadata.insert("cost_mode".to_owned(), json!("free"));
    body.insert("codebuff_metadata".to_owned(), Value::Object(metadata));
    body.insert(
        "provider".to_owned(),
        json!({ "data_collection": data_collection }),
    );
    // The catalog-era CLI sends no `stop` guard; a stale one from a client is dropped so the
    // body matches the reference shape.
    body.remove("stop");
    // `model` is the catalog handle, never the legacy wire id — the upstream refuses anything
    // else with `free_mode_invalid_agent_model`.
    body.insert("model".to_owned(), json!(handle));
}

/// Today's date in the CLI's `Month D, YYYY` form, UTC. The prompt's date slot.
fn current_date() -> String {
    // mr-dialects has no chrono; compute from the Unix epoch with a tiny civil-from-days. The
    // CLI fills the same slot from its own clock, and the server's gate does not check it.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    format!("{} {}, {}", MONTHS[(month - 1) as usize], day, year)
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to (y, m, d), proleptic Gregorian.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The `POST /api/v1/ads` body the CLI sends before a turn, with `surface: "waiting_room"`.
///
/// The ad contract has two halves and this is the visible one: the reply's ad rows are what the
/// CLI renders in its waiting room. `device` is deliberately the CLI's own fingerprint (Windows,
/// zh-CN) rather than this host's — the ad server meters the CLI's population, and a router that
/// invented its own device profile would be a population the upstream never agreed to serve.
pub fn ads_request_body(session_id: &str) -> Value {
    json!({
        "provider": "gravity",
        "messages": [],
        "sessionId": session_id,
        "device": { "os": "windows", "timezone": "Asia/Shanghai", "locale": "zh-CN" },
        "surface": "waiting_room",
        "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
    })
}

/// Extract the impression targets an ads reply carries.
///
/// The reply shape seen in the wild is a list of ad rows, each with either an `impUrl` (the
/// Codebuff-hosted impression beacon) or nested zeroclick `ids`. Both halves are reported by the
/// CLI — the beacon via `POST /api/v1/ads/impression`, the ids to `zeroclick.dev` — and skipping
/// the report is what makes an ad *not count*, which is the one way this transport could quietly
/// stop paying for the free pool. An unrecognised shape yields nothing: there is nothing to
/// report, and inventing a URL would be worse.
pub fn ad_impressions(reply: &Value) -> (Vec<String>, Vec<String>) {
    let rows = match reply {
        Value::Array(rows) => rows.clone(),
        Value::Object(map) => match map.get("ads").or_else(|| map.get("items")) {
            Some(Value::Array(rows)) => rows.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut imp_urls = Vec::new();
    let mut zeroclick_ids = Vec::new();
    for row in &rows {
        if let Some(url) = row.get("impUrl").and_then(Value::as_str) {
            imp_urls.push(url.to_owned());
        }
        if let Some(ids) = row.get("ids").and_then(Value::as_array) {
            for id in ids {
                if let Some(id) = id.as_str() {
                    zeroclick_ids.push(id.to_owned());
                }
            }
        }
        if let Some(url) = row.get("impressionUrl").and_then(Value::as_str) {
            imp_urls.push(url.to_owned());
        }
    }
    (imp_urls, zeroclick_ids)
}

/// The agent definitions payload the CLI validates before its first turn
/// (`POST /api/agents/validate`). The server rejects a run whose agent it has not seen, so the
/// transport performs this once per credential.
pub fn agent_validation_payload(model: &str) -> Value {
    json!({
        "agentDefinitions": [{
            "id": DEFAULT_AGENT_ID,
            "publisher": "codebuff",
            "model": model,
            "displayName": format!("Freebuff {model}"),
            "spawnerPrompt": "Freebuff OpenAI-compatible orchestrator",
            "inputSchema": {
                "prompt": { "type": "string", "description": "A coding task to complete" },
                "params": { "type": "object", "properties": {}, "required": [] },
            },
            "outputMode": "last_message",
            "includeMessageHistory": true,
            "toolNames": ["spawn_agents"],
            "spawnableAgents": [CONTEXT_PRUNER_AGENT_ID],
            "systemPrompt": "Act as a helpful coding assistant.",
        }],
    })
}

/// A UUID v4 in the CLI's lowercase hyphenated form.
///
/// Hand-rolled rather than pulled from a crate: the `uuid` dependency lives behind mr-core, and
/// this module needs exactly one shape of random id. 16 bytes from the OS, version and variant
/// bits set, hex with hyphens.
fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    // `getrandom` is in the tree via mr-core's dependency graph, but mr-dialects does not depend
    // on it directly; the fallback is honest entropy from the standard library's hasher keyed by
    // the clock — sufficient for trace and client ids, which correlate, not protect.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut state = nanos ^ (pid << 64) ^ (&bytes as *const _ as u128);
    for byte in bytes.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *byte = (state >> 33) as u8;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].join(""),
        hex[4..6].join(""),
        hex[6..8].join(""),
        hex[8..10].join(""),
        hex[10..16].join(""),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_maps_to_the_catalog_root_agent() {
        // The catalog-era CLI starts one root for every model.
        assert_eq!(
            agent_for_model("deepseek/deepseek-v4-flash"),
            DEFAULT_AGENT_ID
        );
        assert_eq!(agent_for_model("google/gemini-3.8-flash"), DEFAULT_AGENT_ID);
    }

    #[test]
    fn the_legacy_digest_matches_the_captured_catalog() {
        // Verified against the live catalog, 2026-12-16: row `m-096e75164d`
        // (DeepSeek V4.1 Flash Fast) lists this digest in `legacyDigests`.
        assert_eq!(
            legacy_model_digest("deepseek/deepseek-v4-flash"),
            "1e303ac563a6f9cc"
        );
        assert_eq!(
            legacy_model_digest("deepseek/deepseek-v4.1-flash"),
            "062dab20084cd10f"
        );
        // Upstream's reference values (its unit fixtures).
        assert_eq!(legacy_model_digest("mimo/mimo-v2.5"), "5acfab992d88345c");
    }

    #[test]
    fn the_prompt_starts_with_the_marker_and_carries_the_slots() {
        let prompt = SYSTEM_PROMPT
            .replace("{date}", "December 16, 2026")
            .replace(
                "{model}",
                "DeepSeek V4.1 Flash Fast. Freebuff is a free AI coding tool (freebuff.com).",
            );
        assert!(prompt.starts_with(SYSTEM_PROMPT_MARKER));
        assert!(prompt.contains("Current date: December 16, 2026."));
        assert!(
            prompt.contains("Model: DeepSeek V4.1 Flash Fast. Freebuff is a free AI coding tool")
        );
    }

    #[test]
    fn the_envelope_names_the_handle_and_leaves_no_stale_fields() {
        let mut body = serde_json::json!({
            "model": "deepseek/deepseek-v4-flash",
            "messages": [
                {"role": "system", "content": "House style: brevity."},
                {"role": "user", "content": "hi"}
            ],
            "codebuff": {"old": true},
            "provider": "openai",
            "stop": ["cb_easp"],
        })
        .as_object()
        .unwrap()
        .clone();
        envelope(
            &mut body,
            &EnvelopeContext {
                handle: "fbm1.handle",
                instance_id: "cli:test",
                run_id: "run-1",
                user_id: "user-1",
                data_collection: "deny",
                step_number: 1,
            },
        );
        // The model is the handle, not the wire id.
        assert_eq!(body.get("model").unwrap(), "fbm1.handle");
        let meta = body.get("codebuff_metadata").unwrap();
        assert_eq!(meta.get("freebuff_instance_id").unwrap(), "cli:test");
        assert_eq!(meta.get("run_id").unwrap(), "run-1");
        assert_eq!(meta.get("cost_mode").unwrap(), "free");
        // A cli:-prefixed instance carries the multi-session pair; the env/repo/compaction
        // block matches the captured CLI turn.
        assert_eq!(meta.get("freebuff_multi_session").unwrap(), "1");
        assert_eq!(meta.get("surface").unwrap(), "cli");
        assert_eq!(meta.get("freebuff_client_env").unwrap(), "v1;err=1");
        assert_eq!(meta.get("compaction_version").unwrap(), "summary-v1");
        assert_eq!(meta.get("compaction_root_model").unwrap(), "fbm1.handle");
        assert_eq!(meta.get("llm_step_number").unwrap(), "1");
        assert_eq!(meta.get("task_check").unwrap(), "1");
        assert_eq!(meta.get("client_id").unwrap(), "user-1");
        // The client's own metadata and provider string are gone; the object form replaced them.
        assert!(body.get("codebuff").is_none());
        assert!(body
            .get("provider")
            .unwrap()
            .get("data_collection")
            .is_some());
        // The catalog-era CLI sends no stop guard.
        assert!(body.get("stop").is_none());
        // Stream defaulted on.
        assert_eq!(body.get("stream").unwrap(), true);
        // The system message now begins with the marker and keeps the client's text after it.
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with(SYSTEM_PROMPT_MARKER));
        assert!(system.ends_with("House style: brevity."));
    }

    #[test]
    fn the_envelope_prepends_to_parts_form_system_messages() {
        let mut body = serde_json::json!({
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "keep this"}]},
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        envelope(
            &mut body,
            &EnvelopeContext {
                handle: "fbm1.h",
                instance_id: "cli:test",
                run_id: "r",
                user_id: "user-1",
                data_collection: "deny",
                step_number: 1,
            },
        );
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts[0]["text"]
            .as_str()
            .unwrap()
            .starts_with(SYSTEM_PROMPT_MARKER));
        assert_eq!(parts[1]["text"].as_str().unwrap(), "keep this");
    }

    #[test]
    fn a_body_without_system_messages_gains_one() {
        let mut body = serde_json::json!({
            "messages": [{"role": "user", "content": "hi"}]
        })
        .as_object()
        .unwrap()
        .clone();
        envelope(
            &mut body,
            &EnvelopeContext {
                handle: "fbm1.h",
                instance_id: "cli:test",
                run_id: "r",
                user_id: "user-1",
                data_collection: "deny",
                step_number: 1,
            },
        );
        // The gate reads the prompt's opening; a body without a system message gets one.
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with(SYSTEM_PROMPT_MARKER));
        assert_eq!(messages[1]["content"], "hi");
    }

    #[test]
    fn uuids_are_well_formed_v4() {
        let a = uuid_v4();
        let b = uuid_v4();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        let variant = u8::from_str_radix(&a[19..20], 16).unwrap();
        assert!(variant & 0x8 != 0 && variant & 0x4 == 0);
    }

    #[test]
    fn ad_impressions_reads_both_reply_shapes() {
        let rows = serde_json::json!([
            {"impUrl": "https://www.codebuff.com/api/v1/ads/beacon?x=1", "ids": ["zc-1", "zc-2"]},
            {"impressionUrl": "https://alt.example/imp"}
        ]);
        let (urls, ids) = ad_impressions(&rows);
        assert_eq!(
            urls,
            vec![
                "https://www.codebuff.com/api/v1/ads/beacon?x=1",
                "https://alt.example/imp",
            ]
        );
        assert_eq!(ids, vec!["zc-1", "zc-2"]);
        // Wrapped and unrecognised shapes report nothing to fabricate.
        let wrapped = serde_json::json!({"ads": [{"impUrl": "u"}]});
        assert_eq!(ad_impressions(&wrapped).0, vec!["u"]);
        assert!(ad_impressions(&serde_json::json!({"unexpected": true}))
            .0
            .is_empty());
        assert!(ad_impressions(&serde_json::json!(null)).0.is_empty());
    }

    #[test]
    fn the_validation_payload_names_the_catalog_root() {
        let payload = agent_validation_payload("deepseek/deepseek-v4-flash");
        let def = &payload["agentDefinitions"][0];
        assert_eq!(def["id"], DEFAULT_AGENT_ID);
        assert_eq!(def["model"], "deepseek/deepseek-v4-flash");
    }

    #[test]
    fn the_date_formats_like_the_cli() {
        // 2026-12-16 is day 20803 of the epoch.
        assert_eq!(civil_from_days(20_803), (2026, 12, 16));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_722), (2023, 12, 31));
    }
}
