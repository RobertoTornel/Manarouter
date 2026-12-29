use serde_json::{json, Value};

use super::{
    AccountPolicy, Credential, Inbound, LaneFacts, LaneKind, LaneShape, QuotaRule, Restriction,
    Submission,
};

pub const MCP_ENDPOINT: &str = "https://www.kaggle.com/mcp";
pub const TOOL_SAVE_NOTEBOOK: &str = "save_notebook";
pub const TOOL_CREATE_SESSION: &str = "create_notebook_session";
pub const TOOL_SESSION_STATUS: &str = "get_notebook_session_status";
pub const TOOL_CANCEL_SESSION: &str = "cancel_notebook_session";
pub const TOOL_ACCELERATOR_QUOTA: &str = "get_accelerator_quota";
pub const TOOL_LIST_OUTPUT: &str = "list_notebook_session_output";
pub const TOOL_DOWNLOAD_OUTPUT: &str = "download_notebook_output";
pub const TOOL_USER_PROFILE: &str = "get_user_profile";

pub const API_DOCS: &str = "https://www.kaggle.com/docs/api";
pub const AUTH_REFERENCE: &str =
    "https://github.com/Kaggle/kaggle-cli/blob/main/skills/references/auth.md";
pub const KERNELS_DOCS: &str = "https://github.com/Kaggle/kaggle-cli/blob/main/docs/kernels.md";
pub const NOTEBOOK_DOCS: &str = "https://www.kaggle.com/docs/notebooks#technical-specifications";
pub const GPU_QUOTA_DOCS: &str = "https://www.kaggle.com/docs/efficient-gpu-usage";
pub const TPU_DOCS: &str = "https://www.kaggle.com/docs/tpu";
pub const TERMS: &str = "https://www.kaggle.com/terms";

pub static FACTS: LaneFacts = LaneFacts {
    kind: LaneKind::Kaggle,
    id: "kaggle",
    display: "Kaggle Notebooks",
    shape: LaneShape::Batch,
    inbound: Inbound::None,
    submission: Submission::KernelPush,
    credentials: &[Credential::ApiToken],
    accounts: AccountPolicy::Prohibited {
        clause: "You also may not have, control, or operate under more than one active Kaggle \
                 account or Kaggle User ID",
        source: TERMS,
    },
    max_session_secs: Some(12 * 60 * 60),
    idle_shutdown_secs: None,
    quota: &[
        QuotaRule {
            what: "gpu-hours",
            limit:
                "The quota resets weekly and is 30 hours or sometimes higher depending on demand \
                    and resources",
            reset: Some("weekly"),
            source: GPU_QUOTA_DOCS,
        },
        QuotaRule {
            what: "tpu-hours",
            limit: "up to 20 hours per week of TPUs and up to 9h at a time in a single session",
            reset: Some("weekly"),
            source: TPU_DOCS,
        },
        QuotaRule {
            what: "session-length",
            limit: "12 h for CPU and GPU sessions, 9 h for TPU sessions",
            reset: None,
            source: NOTEBOOK_DOCS,
        },
    ],
    use_scope: Some(Restriction {
        text:
            "You will only use the Services for your own internal, personal, non-commercial use, \
               and not on behalf of or for the benefit of any third party",
        source: TERMS,
    }),
    headline: "Batch only: a submitted kernel takes minutes per call and returns files, never a \
               live response; a second account is a Terms §3 ban, and Kaggle's own docs disagree \
               on whether an idle session dies at 20 or 60 minutes.",
    sources: &[
        API_DOCS,
        AUTH_REFERENCE,
        KERNELS_DOCS,
        NOTEBOOK_DOCS,
        GPU_QUOTA_DOCS,
        TPU_DOCS,
        TERMS,
    ],
};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FineTuneJob {
    pub model: String,
    #[serde(default)]
    pub dataset_sources: Vec<String>,
    pub script: String,
    pub language: String,
    pub enable_internet: bool,
    pub accelerator: Option<String>,
}

impl FineTuneJob {
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("a Kaggle job needs a `model` naming what it runs".into());
        }
        if self.script.trim().is_empty() {
            return Err("a Kaggle job needs a `script` to run".into());
        }
        for source in &self.dataset_sources {
            if !looks_like_a_dataset_slug(source) {
                return Err(format!(
                    "`{source}` is not a Kaggle dataset slug of the form `owner/dataset`"
                ));
            }
        }
        Ok(())
    }

    pub fn validate_as_training(&self) -> Result<(), String> {
        self.validate()?;
        if self.dataset_sources.is_empty() {
            return Err(
                "a fine-tune job needs at least one `dataset_sources` entry: a training run \
                 without data is not a fine-tune"
                    .into(),
            );
        }
        Ok(())
    }
}

fn looks_like_a_dataset_slug(slug: &str) -> bool {
    let mut parts = slug.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) => !owner.trim().is_empty() && !name.trim().is_empty(),
        _ => false,
    }
}

pub fn render_training_script(job: &FineTuneJob) -> Result<String, String> {
    job.validate()?;
    Ok(job.script.clone())
}

pub fn mcp_tool_call(tool: &str, request: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": { "request": request },
        },
    })
}

pub fn save_notebook_request(job: &FineTuneJob, slug: &str) -> Result<Value, String> {
    save_notebook_request_with_timeout(job, slug, MAX_SESSION_TIMEOUT_SECONDS)
}

pub fn save_notebook_request_with_timeout(
    job: &FineTuneJob,
    slug: &str,
    session_timeout_secs: u64,
) -> Result<Value, String> {
    job.validate()?;
    if !slug.contains('/') || slug.split('/').any(str::is_empty) {
        return Err(format!(
            "`{slug}` is not a full Kaggle notebook slug; it needs the `{{username}}/{{kernel-slug}}` form and the username must come from configuration, never be invented"
        ));
    }
    let has_accelerator = job.accelerator.as_deref().is_some_and(|a| !a.is_empty());
    let mut request = json!({
        "slugNullable": slug,
        "hasSlug": true,
        "newTitleNullable": job.model,
        "hasNewTitle": true,
        "textNullable": render_training_script(job)?,
        "hasText": true,
        "languageNullable": job.language,
        "hasLanguage": true,
        "kernelTypeNullable": "script",
        "hasKernelType": true,
        "isPrivateNullable": true,
        "hasIsPrivate": true,
        "enableGpuNullable": has_accelerator,
        "hasEnableGpu": true,
        "enableTpuNullable": false,
        "hasEnableTpu": true,
        "enableInternetNullable": job.enable_internet,
        "hasEnableInternet": true,
        "sessionTimeoutSecondsNullable": session_timeout_secs.min(MAX_SESSION_TIMEOUT_SECONDS),
        "hasSessionTimeoutSeconds": true,
        "kernelExecutionTypeNullable": "SaveAndRunAll",
        "hasKernelExecutionType": true,
        "datasetDataSourcesSetter": job.dataset_sources,
        "modelDataSourcesSetter": [],
    });
    if has_accelerator {
        request["machineShapeNullable"] = job.accelerator.clone().into();
        request["hasMachineShape"] = true.into();
    }
    Ok(request)
}

pub const MAX_SESSION_TIMEOUT_SECONDS: u64 = 43_200;

pub fn create_session_request(
    slug: &str,
    language: &str,
    kernel_type: &str,
    machine_shape: Option<&str>,
    enable_internet: bool,
) -> Value {
    let mut request = json!({
        "slug": slug,
        "languageNullable": language,
        "hasLanguage": true,
        "kernelTypeNullable": kernel_type,
        "hasKernelType": true,
        "enableInternetNullable": enable_internet,
        "hasEnableInternet": true,
    });
    if let Some(shape) = machine_shape.filter(|s| !s.is_empty()) {
        request["machineShapeNullable"] = Value::String(shape.to_owned());
        request["hasMachineShape"] = Value::Bool(true);
    }
    request
}

pub fn session_status_request(
    user_name: &str,
    kernel_slug: &str,
    version_label: Option<&str>,
) -> Value {
    json!({
        "userName": user_name,
        "kernelSlug": kernel_slug,
        "versionLabel": version_label.unwrap_or_default(),
    })
}

pub fn cancel_session_request(kernel_session_id: i64) -> Value {
    json!({ "kernelSessionId": kernel_session_id })
}

pub fn accelerator_quota_request() -> Value {
    json!({})
}

pub fn list_output_request(
    user_name: &str,
    kernel_slug: &str,
    page_size: u32,
    page_token: Option<&str>,
    version_label: Option<&str>,
) -> Value {
    json!({
        "userName": user_name,
        "kernelSlug": kernel_slug,
        "pageSize": page_size,
        "pageToken": page_token.unwrap_or_default(),
        "versionLabel": version_label.unwrap_or_default(),
    })
}

pub fn download_output_request(
    owner_slug: &str,
    kernel_slug: &str,
    file_path: &str,
    version_number: Option<u32>,
) -> Value {
    json!({
        "ownerSlug": owner_slug,
        "kernelSlug": kernel_slug,
        "filePath": file_path,
        "versionNumber": version_number.unwrap_or(0),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpReply {
    Result { is_error: bool, result: Value },
    Error { code: i64, message: String },
}

pub fn parse_mcp_response(body: &str) -> Result<McpReply, String> {
    let trimmed = body.trim();
    let json_payload = if trimmed.starts_with("event:") || trimmed.starts_with("data:") {
        sse_data_payload(trimmed)?
    } else {
        trimmed.to_owned()
    };
    jsonrpc_reply(&json_payload)
}

fn sse_data_payload(body: &str) -> Result<String, String> {
    for line in body.lines() {
        if let Some(payload) = line.strip_prefix("data:") {
            let payload = payload.trim();
            if !payload.is_empty() {
                return Ok(payload.to_owned());
            }
        }
    }
    Err("the MCP endpoint answered with an SSE stream that carried no data line".into())
}

fn jsonrpc_reply(payload: &str) -> Result<McpReply, String> {
    let value: Value =
        serde_json::from_str(payload).map_err(|e| format!("the MCP reply is not JSON: {e}"))?;
    if let Some(error) = value.get("error") {
        return Ok(McpReply::Error {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error")
                .to_owned(),
        });
    }
    let Some(result) = value.get("result") else {
        return Err("the MCP reply carries neither a result nor an error".into());
    };
    Ok(McpReply::Result {
        is_error: result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        result: result.clone(),
    })
}

pub const UNAUTHENTICATED_TEXT: &str = "Unauthenticated";

#[derive(Debug, Clone, PartialEq)]
pub enum ToolOutcome {
    Ok(Value),
    Unauthenticated,
    Failed(String),
}

pub fn first_text_content(result: &Value) -> Option<String> {
    let contents = result.get("content")?.as_array()?;
    contents
        .iter()
        .find_map(|item| item.get("text").and_then(Value::as_str))
        .map(str::to_owned)
}

pub fn classify_tool_result(result: &Value) -> ToolOutcome {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = first_text_content(result);
    if is_error {
        if text.as_deref() == Some(UNAUTHENTICATED_TEXT) {
            return ToolOutcome::Unauthenticated;
        }
        return ToolOutcome::Failed(
            text.unwrap_or_else(|| "the tool failed without a message".into()),
        );
    }
    ToolOutcome::Ok(result.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotebookState {
    Running,
    Complete,
    Failed,
    Cancelled,
}

pub fn map_session_status(result: &Value) -> NotebookState {
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let failure = result
        .get("failureMessage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if failure.contains("cancel") {
        return NotebookState::Cancelled;
    }
    if status.contains("complete") {
        return NotebookState::Complete;
    }
    if status.contains("error") || status.contains("fail") || !failure.is_empty() {
        return NotebookState::Failed;
    }
    if status.contains("cancel") {
        return NotebookState::Cancelled;
    }
    NotebookState::Running
}

pub fn cancelled_is_failed(state: NotebookState) -> bool {
    state == NotebookState::Cancelled
}
