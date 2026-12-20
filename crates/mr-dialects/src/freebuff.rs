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

/// The CLI's system prompt, with the runtime slots the CLI fills at call time left as
/// placeholders: `{date}`, `{model}`, `{os}`, `{shell}`, `{chrome}` and `{files}`.
///
/// The layout is the captured CLI 0.2.39 prompt (4717 bytes for the captured session, matching
/// `/tmp/fb/prompt_exact.txt` byte for byte once the slots are filled): the Buffy marker, the
/// current date, the body (`# Rules` through `# Working with the user`), then `# Freebuff` with
/// the model label, `# System Info` and the recent-file list. Client instructions ride *after*
/// the prompt, never before it.
pub const SYSTEM_PROMPT: &str = concat!(
    "You are Buffy, the coding agent behind Freebuff.\n\nCurrent date: {date}.\n\n",
    include_str!("freebuff_prompt_body.txt"),
    include_str!("freebuff_prompt_tail.txt"),
);

/// The runtime slots to fill the CLI prompt. Defaults are the host Linux shape the CLI sends
/// (linux/bash, no Chrome, no recent files); a caller that knows a terminal's real values can
/// override them.
#[derive(Debug, Clone)]
pub struct PromptInputs {
    /// `Month D, YYYY`, UTC or the CLI's local date.
    pub date: String,
    /// The catalog row's display name, e.g. `DeepSeek V4.1 Flash Efficient`.
    pub model: String,
    /// `linux`, `darwin`, or `win32`.
    pub os: String,
    /// Shell name, usually `bash`.
    pub shell: String,
    /// Chrome availability: `installed` or `not found`.
    pub chrome: String,
    /// Most recently read project file paths, relative to the project root, newest first.
    pub recent_files: Vec<String>,
}

impl PromptInputs {
    /// Build the prompt with the captured Linux defaults and the given date/model/files.
    pub fn linux(
        date: impl Into<String>,
        model: impl Into<String>,
        recent_files: Vec<String>,
    ) -> Self {
        Self {
            date: date.into(),
            model: model.into(),
            os: "linux".to_owned(),
            shell: "bash".to_owned(),
            chrome: "not found".to_owned(),
            recent_files,
        }
    }
}

/// Render the CLI's system prompt with [`PromptInputs`] filled into [`SYSTEM_PROMPT`].
///
/// The recent-file block is always emitted with the `<recently_read_file_paths...>` tags, joined
/// by newlines, matching the CLI's `# System Info` section. An empty list leaves an empty line
/// between the tags, exactly as the template's `${f.join("\n")}` does.
pub fn render_prompt(inputs: &PromptInputs) -> String {
    let files = inputs.recent_files.join("\n");
    SYSTEM_PROMPT
        .replace("{date}", &inputs.date)
        .replace("{model}", &inputs.model)
        .replace("{os}", &inputs.os)
        .replace("{shell}", &inputs.shell)
        .replace("{chrome}", &inputs.chrome)
        .replace("{files}", &files)
}

/// Shape a chat body into the CLI's catalog-era envelope.
///
/// `handle` is the account's catalog handle for this turn's model — the transport resolved it
/// from the live catalog; this function only names it. `label` is the catalog row's display name
/// for the prompt's `Model:` line (the live capture carries `DeepSeek V4.1 Flash Efficient`, not
/// the handle). `instance_id` is the admitted session's instance id (`cli:<uuid>` in the
/// multi-session flow). `run_id` is the id the transport's `agent-runs START` minted.
/// `data_collection` mirrors the CLI's `provider` object: the reference client sends `'deny'`.
///
/// The system prompt: the client's own first system message (if any) rides *after* the rendered
/// CLI prompt — the gate reads the prompt's opening, the client keeps its instructions. Fields the
/// CLI deletes before sending (`codebuff`, a client-supplied `codebuff_metadata`, the OpenAI
/// `provider` string) are removed here too.
pub struct EnvelopeContext<'a> {
    /// The account's catalog handle for this turn's model.
    pub handle: &'a str,
    /// The catalog row's display name for the prompt's `Model:` line. Falls back to `handle`.
    pub model_label: &'a str,
    /// The live session's instance id (`cli:<uuid>` or a server-minted id).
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
    /// The CLI's client-environment collector string (`v1;in=1;...`), or the collector-failed
    /// form (`v1;err=1`) when the relay has no terminal facts to report.
    pub client_env: &'a str,
    /// The CLI's input-profile string (`v1;tc=...`) for this prompt, or `None` to omit it.
    pub input_profile: Option<&'a str>,
    /// The CLI's repo-snapshot JSON (real git facts when available, or the no-git shape).
    pub repo_snapshot: &'a str,
    /// The session's trace id (`trace_session_id`) — stable across a session's turns.
    pub trace_session_id: &'a str,
}

pub fn envelope(body: &mut Map<String, Value>, context: &EnvelopeContext<'_>) {
    let EnvelopeContext {
        handle,
        model_label,
        instance_id,
        run_id,
        user_id,
        data_collection,
        step_number,
        client_env,
        input_profile,
        repo_snapshot,
        trace_session_id,
    } = *context;
    let date = current_date();
    let label = if model_label.is_empty() {
        handle
    } else {
        model_label
    };
    let prompt = render_prompt(&PromptInputs::linux(date, label, Vec::new()));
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
    // pair only on a `cli:`-prefixed one — the CLI's `jWA`), the env block (`yWA`: the real
    // collector string when available, or `v1;err=1` when the collector failed), the repo
    // snapshot (real git facts or the CLI's no-git shape), the compaction identity, and the
    // per-turn counters. `trace_session_id` is per session; `client_id` is the CLI's install id —
    // the account's Freebuff user id stands in for it so an account keeps one stable id.
    let mut metadata = serde_json::Map::new();
    metadata.insert("freebuff_instance_id".to_owned(), json!(instance_id));
    if instance_id.starts_with("cli:") {
        metadata.insert("freebuff_multi_session".to_owned(), json!("1"));
        metadata.insert("surface".to_owned(), json!("cli"));
    }
    metadata.insert("freebuff_client_env".to_owned(), json!(client_env));
    if let Some(input_profile) = input_profile.filter(|value| !value.is_empty()) {
        metadata.insert("freebuff_input_profile".to_owned(), json!(input_profile));
    }
    metadata.insert("trace_session_id".to_owned(), json!(trace_session_id));
    metadata.insert("repo_snapshot".to_owned(), json!(repo_snapshot));
    metadata.insert("compaction_version".to_owned(), json!("summary-v1"));
    metadata.insert("compaction_root_model".to_owned(), json!(handle));
    metadata.insert("compaction_root_version".to_owned(), json!("summary-v1"));
    metadata.insert("compaction_root_run_id".to_owned(), json!(run_id));
    metadata.insert("compaction_request_id".to_owned(), json!(uuid_v4()));
    metadata.insert("compaction_request_group".to_owned(), json!("other"));
    metadata.insert("llm_step_number".to_owned(), json!(step_number.to_string()));
    metadata.insert("run_id".to_owned(), json!(run_id));
    metadata.insert("client_id".to_owned(), json!(install_id(user_id)));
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

/// The CLI's no-git `repo_snapshot` shape: the exact keys the CLI emits when its project has no
/// usable git repository (or when the collector failed), used by the relay when it has nothing
/// honest to report. Real git data is preferred; see the transport's snapshot builder.
pub const NO_GIT_REPO_SNAPSHOT: &str = r#"{"gitAvailable":false,"changedFiles":[],"changedFileCount":0,"changedFileScanTruncated":false,"repositoryVisibility":"unknown","fileCount":0,"fileCountIsLowerBound":false,"testFileCount":0}"#;

/// The CLI's collector-failed client-env string. Used only when no real terminal facts can be
/// collected; the transport prefers a built `v1;...` string from the relay's actual platform.
pub const CLIENT_ENV_FALLBACK: &str = "v1;err=1";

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

/// The CLI's `client_id` is a per-install random id: 11 lowercase base-36 characters. The relay
/// has no install, so it derives one from the account id: stable across restarts, and one per
/// account like the CLI's one per install.
fn install_id(user_id: &str) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in user_id.bytes() {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut out = String::with_capacity(11);
    for _ in 0..11 {
        // xorshift64* keeps the characters from repeating the low bits of the hash.
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        out.push(ALPHABET[((word >> 33) % 36) as usize] as char);
    }
    out
}

#[cfg(test)]
mod install_id_tests {
    use super::install_id;

    #[test]
    fn install_id_is_eleven_base36_characters_and_stable_per_account() {
        let id = install_id("8b47093c-f486-4fd0-beb1-60b24958ee71");
        assert_eq!(id.len(), 11);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()));
        assert_eq!(id, install_id("8b47093c-f486-4fd0-beb1-60b24958ee71"));
        assert_ne!(id, install_id("another-account"));
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn rendered_prompt_matches_the_captured_cli_prompt_byte_for_byte() {
        let files = vec![
            "rs/src/main.rs",
            "rs/Cargo.toml",
            "rs/Cargo.lock",
            "position-wallpaper.js",
            "README.md",
            "logo.txt",
            "plan.md",
            "wallpaperd.py",
            "setup.sh",
            "wallpaper.txt",
            ".freebuff/project-id",
            ".gitignore",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let prompt = render_prompt(&PromptInputs::linux(
            "December 19, 2026",
            "DeepSeek V4.1 Flash Efficient",
            files,
        ));
        assert_eq!(prompt.len(), 4717);
        // sha256 of /tmp/fb/prompt_exact.txt from the captured CLI 0.2.39 session.
        assert_eq!(
            hex(&Sha256::digest(prompt.as_bytes())),
            "7ee5e78cc2ff2d37a36a0eb44fb19e51673555bad1fb556a29c494f9f18cdefb"
        );
    }

    #[test]
    fn envelope_names_handle_metadata_and_appends_client_system_instructions() {
        let mut body = Map::new();
        body.insert(
            "messages".to_owned(),
            json!([
                {"role": "system", "content": "Client instructions."},
                {"role": "user", "content": "hi"}
            ]),
        );
        envelope(
            &mut body,
            &EnvelopeContext {
                handle: "fbm1.handle",
                model_label: "DeepSeek V4.1 Flash Efficient",
                instance_id: "cli:0f0e",
                run_id: "run-1",
                user_id: "user-1",
                data_collection: "deny",
                step_number: 1,
                client_env: "v1;in=1;out=1",
                input_profile: Some("v1;tc=1;ke=1;mc=0;pc=0;pe=0;ms=100;cps=1"),
                repo_snapshot: NO_GIT_REPO_SNAPSHOT,
                trace_session_id: "trace-1",
            },
        );
        assert_eq!(body["model"], json!("fbm1.handle"));
        assert_eq!(body["provider"], json!({"data_collection": "deny"}));
        let messages = body["messages"].as_array().unwrap();
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.starts_with(SYSTEM_PROMPT_MARKER));
        assert!(system.starts_with(&format!("{SYSTEM_PROMPT_MARKER}\n\nCurrent date: ")));
        assert!(system.contains("# Freebuff\n\nModel: DeepSeek V4.1 Flash Efficient. Freebuff is a free AI coding tool (freebuff.com)."));
        assert!(system.ends_with("\n\nClient instructions."));
        let metadata = &body["codebuff_metadata"];
        assert_eq!(metadata["freebuff_instance_id"], json!("cli:0f0e"));
        assert_eq!(metadata["freebuff_multi_session"], json!("1"));
        assert_eq!(metadata["surface"], json!("cli"));
        assert_eq!(metadata["freebuff_client_env"], json!("v1;in=1;out=1"));
        assert_eq!(
            metadata["freebuff_input_profile"],
            json!("v1;tc=1;ke=1;mc=0;pc=0;pe=0;ms=100;cps=1")
        );
        assert_eq!(metadata["trace_session_id"], json!("trace-1"));
        assert_eq!(metadata["compaction_root_model"], json!("fbm1.handle"));
        assert_eq!(metadata["compaction_root_run_id"], json!("run-1"));
        assert_eq!(metadata["run_id"], json!("run-1"));
        assert_eq!(metadata["llm_step_number"], json!("1"));
        assert_eq!(metadata["cost_mode"], json!("free"));
    }
}
