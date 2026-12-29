use serde_json::{json, Map, Value};

pub const DEFAULT_AGENT_ID: &str = "base3-free-catalog";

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

pub const SYSTEM_PROMPT_MARKER: &str = "You are Buffy, the coding agent behind Freebuff.";

pub const SYSTEM_PROMPT: &str = concat!(
    "You are Buffy, the coding agent behind Freebuff.\n\nCurrent date: {date}.\n\n",
    include_str!("freebuff_prompt_body.txt"),
    include_str!("freebuff_prompt_tail.txt"),
);

#[derive(Debug, Clone)]
pub struct PromptInputs {
    pub date: String,
    pub model: String,
    pub os: String,
    pub shell: String,
    pub chrome: String,
    pub recent_files: Vec<String>,
}

impl PromptInputs {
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

pub struct EnvelopeContext<'a> {
    pub handle: &'a str,
    pub model_label: &'a str,
    pub instance_id: &'a str,
    pub run_id: &'a str,
    pub user_id: &'a str,
    pub data_collection: &'a str,
    pub step_number: u32,
    pub client_env: &'a str,
    pub input_profile: Option<&'a str>,
    pub repo_snapshot: &'a str,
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
    let has_system = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        });
    if !has_system {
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
    if body.get("stream").is_none() {
        body.insert("stream".to_owned(), json!(true));
    }
    body.remove("codebuff");
    body.remove("codebuff_metadata");
    body.remove("provider");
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
    body.remove("stop");
    body.insert("model".to_owned(), json!(handle));
}

pub const NO_GIT_REPO_SNAPSHOT: &str = r#"{"gitAvailable":false,"changedFiles":[],"changedFileCount":0,"changedFileScanTruncated":false,"repositoryVisibility":"unknown","fileCount":0,"fileCountIsLowerBound":false,"testFileCount":0}"#;

fn current_date() -> String {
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

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn uuid_v4() -> String {
    mr_core::ids::new_id()
}

fn install_id(user_id: &str) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in user_id.bytes() {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut out = String::with_capacity(11);
    for _ in 0..11 {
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
