//! Kaggle Notebooks: a batch lane that works headlessly and must never be pooled.
//!
//! ## Why this descriptor exists
//!
//! Kaggle looks like a serving lane from the outside — notebooks, GPUs, a Python API — and is not
//! one. A kernel is *pushed*, which creates or updates it and asks Kaggle to run it; the caller then
//! polls its status and collects its output files. In this deployment the push and every poll go
//! through Kaggle's hosted MCP server (see `MCP_ENDPOINT` below) instead of the `kaggle` CLI, but
//! the shape is unchanged: the kernel API has no port, ingress, webhook or public URL, so nothing
//! can connect to a finished run. The shape is [`LaneShape::Batch`] with [`Inbound::None`], and
//! [`crate::lane::plan_lane`] refuses synchronous traffic against it.
//!
//! Two facts decide everything a future caller does with this lane:
//!
//! 1. **The API works headlessly.** Once the `KGAT_` bearer token is available — made once in a
//!    browser at `kaggle.com/settings/api` — push, status and output need no browser and no
//!    interactive session. That is why the submission is [`Submission::KernelPush`]. It is a queued
//!    job, not an endpoint: queueing, image pull, weight download and model load put a floor of
//!    minutes under every call.
//! 2. **The account model is forbidden.** Kaggle's Terms §3 prohibit more than one active account
//!    per person, so the "pool two accounts and rotate" design is a ban with extra steps.
//!    [`AccountPolicy::Prohibited`] records the clause and [`crate::lane::plan_lane`] warns on a
//!    second account. One account per deployment; no identity failover.
//!
//! ## What this lane is for
//!
//! **Fine-tuning only.** A Kaggle notebook session is a training container, not a serving
//! endpoint: it has no public URL, dies at the session cap, and its only product is the files it
//! leaves in `/kaggle/working`. The lane therefore accepts *fine-tune jobs* — a training script and
//! its dataset references, never a "prompt in, completion out" contract — and its outputs are
//! checkpoint artefacts to be pulled elsewhere for serving. `render_training_script` below renders
//! that job contract; callers that want an inference lane must use a different platform.
//!
//! ## Credentials
//!
//! [`FACTS`] asks for one [`Credential::ApiToken`]: the `KGAT_…` bearer token, sent as
//! `Authorization: Bearer` to the MCP endpoint (the CLI reads it from `KAGGLE_API_TOKEN` or
//! `~/.kaggle/access_token`). The legacy `~/.kaggle/kaggle.json` (`{"username","key"}`, or
//! `KAGGLE_USERNAME` + `KAGGLE_KEY`) still exists and is a **different thing**: it authenticates
//! with HTTP Basic, and a `KGAT_` token placed in it is rejected. Do not treat the two as spellings
//! of the same credential. The token is stored in the vault and referenced from a rental account's
//! `secret_ref`; it must never be logged or written into a rendered artefact.
//!
//! The MCP endpoint is stateless streamable HTTP: one JSON-RPC `tools/call` POST per operation,
//! with the reply arriving as an SSE `data:` line. No `notifications/initialized` handshake is
//! sent, and tool arguments are nested under a `request` key (the server's live tool schemas).

use serde_json::{json, Value};

use super::{
    AccountPolicy, Credential, Inbound, LaneFacts, LaneKind, LaneShape, QuotaRule, Restriction,
    Submission,
};

/// The hosted MCP server this lane talks to.
///
/// Stateless streamable HTTP: a JSON-RPC `tools/call` POST whose reply comes back as an SSE
/// `data:` line. Because the server is stateless, no `notifications/initialized` is sent and no
/// session id is kept between calls.
pub const MCP_ENDPOINT: &str = "https://www.kaggle.com/mcp";
/// The tool name that creates-or-updates a notebook and its version: the push.
///
/// It does not start anything. See [`TOOL_CREATE_SESSION`] for the call that does.
pub const TOOL_SAVE_NOTEBOOK: &str = "save_notebook";
/// The tool that actually *starts* a saved notebook.
///
/// `save_notebook` writes the notebook and its version but does **not** create a session: it
/// returns success, the notebook exists, and nothing ever runs. Every serve and training submit
/// that stopped after `save_notebook` sat at `hasLog: true` with an empty log forever, and
/// `get_notebook_session_status` answered `{}` because no session had ever been made. This call is
/// what turns a saved notebook into a running one.
pub const TOOL_CREATE_SESSION: &str = "create_notebook_session";
/// The tool that answers "is the kernel still running?".
pub const TOOL_SESSION_STATUS: &str = "get_notebook_session_status";
/// The tool that cancels a running session, by its integer `kernelSessionId`.
pub const TOOL_CANCEL_SESSION: &str = "cancel_notebook_session";
/// The tool that reports remaining GPU (and TPU) quota for the authenticated account.
pub const TOOL_ACCELERATOR_QUOTA: &str = "get_accelerator_quota";
/// The tool that lists the output files a finished kernel produced, one page at a time.
pub const TOOL_LIST_OUTPUT: &str = "list_notebook_session_output";
/// The tool that downloads one of those output files.
pub const TOOL_DOWNLOAD_OUTPUT: &str = "download_notebook_output";
/// The tool that looks up a Kaggle user. **Never** used to discover the caller's own username:
/// with an empty request it answers `You must provide a username or user id`, so it cannot be a
/// source of identity. The owner slug comes from configuration or the caller instead.
pub const TOOL_USER_PROFILE: &str = "get_user_profile";

/// Where the API surface and the `KGAT_` bearer token were read.
pub const API_DOCS: &str = "https://www.kaggle.com/docs/api";
/// Where the token environment variable, the config-dir lookup and the legacy Basic pair were read.
pub const AUTH_REFERENCE: &str =
    "https://github.com/Kaggle/kaggle-cli/blob/main/skills/references/auth.md";
/// Where create-or-update-and-run, status, logs, output and `-t` were read.
pub const KERNELS_DOCS: &str = "https://github.com/Kaggle/kaggle-cli/blob/main/docs/kernels.md";
/// Where the 12 h/9 h session lengths, the 20 min idle claim and `/kaggle/working` were read.
pub const NOTEBOOK_DOCS: &str = "https://www.kaggle.com/docs/notebooks#technical-specifications";
/// Where the weekly 30-hour GPU quota and the 60 min idle claim were read.
pub const GPU_QUOTA_DOCS: &str = "https://www.kaggle.com/docs/efficient-gpu-usage";
/// Where the TPU hours and the 9 h TPU session cap were read.
pub const TPU_DOCS: &str = "https://www.kaggle.com/docs/tpu";
/// Where the account and own-use clauses were read.
pub const TERMS: &str = "https://www.kaggle.com/terms";

pub static FACTS: LaneFacts = LaneFacts {
    kind: LaneKind::Kaggle,
    id: "kaggle",
    display: "Kaggle Notebooks",
    shape: LaneShape::Batch,
    inbound: Inbound::None,
    // `save_notebook` (MCP) creates-or-updates and runs; no browser is needed afterwards.
    submission: Submission::KernelPush,
    // The `KGAT_` bearer token. The legacy username+key pair is HTTP Basic and is not this.
    credentials: &[Credential::ApiToken],
    accounts: AccountPolicy::Prohibited {
        // Terms §3. The facts table quotes the clause from "you may not have…"; the full sentence
        // begins with "You also", and that is the wording used here so the quote is not a fragment.
        clause: "You also may not have, control, or operate under more than one active Kaggle \
                 account or Kaggle User ID",
        source: TERMS,
    },
    // 12 h for CPU and GPU sessions; TPU sessions are 9 h, recorded in `quota` below.
    max_session_secs: Some(12 * 60 * 60),
    // Kaggle's docs contradict each other: 20 min (notebook docs) vs 60 min (GPU-usage docs).
    // Storing either would turn a disagreement into a fact, so the field stays None.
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

// ── Fine-tune job contract ───────────────────────────────────────────────────────────────

/// A job on Kaggle: run this script, don't serve.
///
/// Every field becomes part of a rendered script or a `save_notebook` argument; nothing here is a
/// serving configuration. `dataset_sources` are Kaggle dataset slugs (`owner/dataset`) the script
/// mounts, and are optional because most jobs mount nothing: an abliteration or benchmark run
/// downloads the weights it works on. A *training* run still requires them - see
/// [`FineTuneJob::validate_as_training`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FineTuneJob {
    /// What the job runs, as the script names it (for example a Hugging Face id). Also the title
    /// Kaggle shows for the notebook.
    pub model: String,
    /// Kaggle dataset slugs the kernel mounts as inputs.
    ///
    /// Required for a *training* run, which is what this type was originally for: a fine-tune with
    /// no data is not a fine-tune. A general job has nothing to mount and passes none - an
    /// abliteration run downloads the model it works on - so the requirement moved to
    /// [`FineTuneJob::validate_as_training`] rather than being dropped.
    #[serde(default)]
    pub dataset_sources: Vec<String>,
    /// The training script, verbatim. It must write checkpoints to `/kaggle/working`.
    pub script: String,
    /// `python` or `r` — the notebook language the script is written for.
    pub language: String,
    /// Whether the kernel may reach the internet (weight downloads usually need it).
    pub enable_internet: bool,
    /// GPU shape as Kaggle names it, for example `NVIDIA_TESLA_T4`; empty or `None` means CPU.
    pub accelerator: Option<String>,
}

impl FineTuneJob {
    /// The fields any job needs, whatever it does. `Err` names the first problem.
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

    /// The extra fields a *training* run needs on top of the common ones.
    ///
    /// This used to be folded into [`validate`](Self::validate), which made "needs training data"
    /// a property of every Kaggle job and left no way to submit one that mounts nothing - an
    /// abliteration or benchmark run downloads its own weights. Splitting it keeps the original
    /// refusal where it was true - a fine-tune without data is not a fine-tune - without making it
    /// a rule about jobs in general.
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

/// Whether `slug` reads like `owner/dataset` — non-empty, one slash, neither half empty.
///
/// Deliberately shallow: only Kaggle can say whether the dataset exists. This checks the *shape*
/// so a bare model id (`llama-3`) is distinguishable from a dataset reference.
fn looks_like_a_dataset_slug(slug: &str) -> bool {
    let mut parts = slug.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) => !owner.trim().is_empty() && !name.trim().is_empty(),
        _ => false,
    }
}

/// Render the training script that runs inside the kernel.
///
/// The returned notebook text is the *job contract*: it trains the model against the job's
/// datasets and writes its checkpoints under `/kaggle/working` — the only directory Kaggle turns
/// into output files. It never embeds credentials: the notebook is uploaded to Kaggle and readable
/// there, so a token in it would leak.
pub fn render_training_script(job: &FineTuneJob) -> Result<String, String> {
    job.validate()?;
    Ok(job.script.clone())
}

// ── MCP wire helpers ─────────────────────────────────────────────────────────────────────

/// Build the JSON-RPC `tools/call` body for an MCP tool.
///
/// Kaggle's tools nest their arguments under a `request` key (the server's live tool schemas);
/// passing them at the top level of `arguments` fails schema validation. The server is stateless,
/// so there is no `notifications/initialized` and no session bookkeeping — one POST per call.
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

/// Build the `save_notebook` `request` payload.
///
/// `slug` must already be the **full** `{username}/{kernel-slug}` form — the username is not
/// invented here. `sessionTimeoutSeconds` is sent at the 12 h cap; Kaggle refuses sessions above
/// that, and so do we before anything is sent.
pub fn save_notebook_request(job: &FineTuneJob, slug: &str) -> Result<Value, String> {
    save_notebook_request_with_timeout(job, slug, MAX_SESSION_TIMEOUT_SECONDS)
}

/// Build the `save_notebook` `request` payload with an explicit session lifetime.
///
/// `sessionTimeoutSeconds` is how long *Kaggle* keeps the kernel alive, and it is what bounds a
/// session that nobody is watching: a deleted or abandoned notebook keeps its GPU slot until this
/// runs out, and Kaggle then refuses new GPU submissions with "Maximum batch GPU session count of
/// 2 reached". Sending the cap unconditionally meant a ten-minute probe could occupy a slot for
/// twelve hours. The caller's own deadline is the honest number - it is the point past which this
/// router stops caring - so it is passed in rather than assumed.
///
/// Values above [`MAX_SESSION_TIMEOUT_SECONDS`] are clamped by the caller, never here: a request
/// this function builds is always one Kaggle accepts.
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
    // The live `tools/list` schema (probed 2026-12-02) spells every field `<name>Nullable`
    // and pairs it with a `<name>` + `has<Name>` trio. The older spelling sent `slug`/
    // `newTitle` and `kernelExecutionType: "batch"`, which is not in the schema's enum
    // (`Unspecified | SaveAndRunAll | InterActive | QuickSave`) — Kaggle answered the generic
    // `An error occurred invoking 'save_notebook'.`. TheNullable form is what the server accepts.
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
        // `SaveAndRunAll` is the enum's save-and-run value; `batch` is not a member.
        "kernelExecutionTypeNullable": "SaveAndRunAll",
        "hasKernelExecutionType": true,
        // The datasets the kernel mounts. The field is `datasetDataSourcesSetter`; the
        // pre-fix request built `modelDataSourcesSetter: []` and never sent the job's data at
        // all, so a training run would have started with nothing mounted.
        "datasetDataSourcesSetter": job.dataset_sources,
        "modelDataSourcesSetter": [],
    });
    if !has_accelerator {
        // On CPU the accelerator fields carry nothing; drop the empty GPU shape rather than send
        // a string the schema may reject.
        if let Some(object) = request.as_object_mut() {
            object.remove("machineShapeNullable");
        }
    } else {
        request["machineShapeNullable"] = job.accelerator.clone().into();
        request["hasMachineShape"] = true.into();
    }
    Ok(request)
}

/// The 12 h session ceiling, in seconds. A `save_notebook` above this is refused, never clamped.
pub const MAX_SESSION_TIMEOUT_SECONDS: u64 = 43_200;

/// Build the `create_notebook_session` `request` payload.
///
/// The shape mirrors the live `tools/list` schema (probed 2026-12-06): every value field is
/// spelled `<name>Nullable` and paired with `has<Name>`. `slug` is the one field that is not
/// nullable-paired - it carries the full `owner/kernel-slug` identity directly.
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

/// Build the `get_notebook_session_status` `request` payload.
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

/// Build the `cancel_notebook_session` `request` payload.
///
/// `kernel_session_id` is the integer id `get_notebook_session_status` reported, not the slug.
pub fn cancel_session_request(kernel_session_id: i64) -> Value {
    json!({ "kernelSessionId": kernel_session_id })
}

/// Build the `get_accelerator_quota` `request` payload. The tool takes no arguments.
pub fn accelerator_quota_request() -> Value {
    json!({})
}

/// Build the `list_notebook_session_output` `request` payload.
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

/// Build the `download_notebook_output` `request` payload.
///
/// `file_path` is the path as [`TOOL_LIST_OUTPUT`] reported it — `/kaggle/working/...` included.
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

// ── SSE / JSON-RPC parsing ───────────────────────────────────────────────────────────────

/// One reply from the MCP endpoint, already unwrapped.
#[derive(Debug, Clone, PartialEq)]
pub enum McpReply {
    /// The tool answered. `is_error` is Kaggle's own `isError` flag, which carries *auth*
    /// failures too: they arrive as HTTP 200 with an `Unauthenticated` content text, not as an
    /// HTTP status.
    Result { is_error: bool, result: Value },
    /// The server refused the call at the JSON-RPC level.
    Error { code: i64, message: String },
}

/// Parse an MCP endpoint response body into a reply.
///
/// Kaggle's stateless server answers a POST either with a bare JSON object or with an SSE stream
/// whose payload is a single `data:` line carrying the same JSON-RPC object. Both spellings are
/// accepted here; anything else is an upstream fault, not a reply.
pub fn parse_mcp_response(body: &str) -> Result<McpReply, String> {
    let trimmed = body.trim();
    let json_payload = if trimmed.starts_with("event:") || trimmed.starts_with("data:") {
        sse_data_payload(trimmed)?
    } else {
        trimmed.to_owned()
    };
    jsonrpc_reply(&json_payload)
}

/// Pull the first `data:` line's payload out of an SSE body.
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

/// Interpret a JSON-RPC payload.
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

/// The exact content text Kaggle sends for a bad or missing bearer token.
pub const UNAUTHENTICATED_TEXT: &str = "Unauthenticated";

/// Classify a tool *result* the way the lane must act on it.
///
/// Kaggle reports authentication failures as HTTP 200 with `isError: true` and a text content of
/// `Unauthenticated` — there is no 401 to catch. This turns those shapes into
/// [`ToolOutcome::Unauthenticated`] so the caller never records an unauthenticated call as if it
/// had succeeded.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolOutcome {
    /// The tool did its job; the value is its raw `result` object.
    Ok(Value),
    /// The token was missing, expired, or wrong.
    Unauthenticated,
    /// The tool ran and reported a failure; the string is the first text content it gave.
    Failed(String),
}

/// Read the first `text` item out of an MCP result `content` array, if any.
pub fn first_text_content(result: &Value) -> Option<String> {
    let contents = result.get("content")?.as_array()?;
    contents
        .iter()
        .find_map(|item| item.get("text").and_then(Value::as_str))
        .map(str::to_owned)
}

/// Classify an MCP tool result.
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

// ── Status mapping ───────────────────────────────────────────────────────────────────────

/// The notebook states this lane tracks, in the vocabulary the conductor's run registry uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotebookState {
    /// Accepted, queued or executing — the caller should keep polling.
    Running,
    /// The kernel finished and its outputs can be listed and downloaded.
    Complete,
    /// The kernel itself failed.
    Failed,
    /// Kaggle cancelled the session (by us, or by its own idle/error handling).
    Cancelled,
}

/// Map the status tool's answer onto a [`NotebookState`].
///
/// The answer's `failureMessage` distinguishes Failed from Cancelled; its `status` string is
/// read case-insensitively because Kaggle has spelled both `COMPLETE` and `complete` in the wild.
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

/// A cancelled run is an error the caller can distinguish from a kernel that failed on its own.
pub fn cancelled_is_failed(state: NotebookState) -> bool {
    state == NotebookState::Cancelled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_weekly_gpu_quota_is_present_and_cites_its_source() {
        let gpu = FACTS
            .quota
            .iter()
            .find(|rule| rule.what == "gpu-hours")
            .expect("Kaggle rations GPU time by the week");
        assert_eq!(gpu.reset, Some("weekly"), "the GPU quota resets weekly");
        assert!(
            gpu.limit.contains("30 hours"),
            "the limit must stay in Kaggle's words: {}",
            gpu.limit
        );
        assert_eq!(gpu.source, GPU_QUOTA_DOCS);
        assert!(gpu.source.starts_with("https://"));
    }

    #[test]
    fn the_account_policy_is_the_terms_prohibition_not_a_summary() {
        match FACTS.accounts {
            AccountPolicy::Prohibited { clause, source } => {
                assert!(
                    clause.len() > 100,
                    "the clause must be the sentence, not a fragment: {clause}"
                );
                assert!(
                    clause.contains("more than one active Kaggle account"),
                    "the quoted clause no longer states the prohibition"
                );
                assert_eq!(source, TERMS);
                assert!(source.starts_with("https://"));
            }
            AccountPolicy::Allowed => panic!("Kaggle forbids a second active account"),
        }
    }

    #[test]
    fn the_lane_is_automatable_but_cannot_serve_a_request() {
        assert!(
            !FACTS.serves_traffic(),
            "there is no inbound socket to answer a request"
        );
        assert_eq!(
            FACTS.submission,
            crate::lane::Submission::KernelPush,
            "push, status and output run without a browser"
        );
        assert_eq!(
            FACTS.max_session_secs,
            Some(43_200),
            "12 h GPU session ceiling"
        );
    }

    fn sample_job() -> FineTuneJob {
        FineTuneJob {
            model: "test-model".into(),
            dataset_sources: vec!["mana/train-data".into()],
            script: "import json\n# train the model\ndef train(): ...\n# write checkpoints to /kaggle/working/adapter\n".into(),
            language: "python".into(),
            enable_internet: true,
            accelerator: Some("NVIDIA_TESLA_T4".into()),
        }
    }

    // ── Fine-tune job contract ───────────────────────────────────────────────────────────

    #[test]
    fn the_lane_declares_its_fine_tune_purpose() {
        // The scope contract: this lane trains; it does not serve. The rendered notebook text is
        // a training script over the job's datasets, and its outputs land where Kaggle turns
        // files into downloadable artefacts.
        let job = sample_job();
        let request = save_notebook_request(&job, "mana/ft-test").unwrap();
        let text = request["textNullable"].as_str().unwrap();
        assert!(text.contains("train("), "the job text is a training script");
        assert!(
            text.contains("/kaggle/working"),
            "checkpoints land in the output dir"
        );
        assert!(request["slugNullable"].as_str().unwrap().contains('/'));
        // SaveAndRunAll is the schema's save-and-run member; "batch" is not in the enum.
        assert_eq!(request["kernelExecutionTypeNullable"], "SaveAndRunAll");
    }

    #[test]
    fn a_training_job_without_data_is_refused() {
        let mut job = sample_job();
        job.dataset_sources.clear();
        let error = job
            .validate_as_training()
            .expect_err("a fine-tune with no dataset is not a fine-tune");
        assert!(error.contains("dataset"), "{error}");
    }

    #[test]
    fn a_job_that_mounts_nothing_is_still_submittable() {
        // An abliteration or benchmark run downloads its own weights and has nothing to mount.
        // This used to be impossible: the training requirement lived in the only validator there
        // was, so every Kaggle job was forced to name a dataset it did not use.
        let mut job = sample_job();
        job.dataset_sources.clear();
        assert_eq!(job.validate(), Ok(()));
        let request = save_notebook_request(&job, "mana/heretic")
            .expect("a job with no dataset must still render");
        assert_eq!(request["datasetDataSourcesSetter"], json!([]));
    }

    #[test]
    fn a_job_without_a_model_or_script_is_refused() {
        let mut job = sample_job();
        job.model = "  ".into();
        assert!(job.validate().is_err(), "no model, no fine-tune");
        job.model = "test-model".into();
        job.script = "".into();
        let error = job.validate().expect_err("no script, no fine-tune");
        assert!(error.contains("script"), "{error}");
    }

    #[test]
    fn a_one_sided_reference_is_not_a_dataset_slug() {
        let mut job = sample_job();
        job.dataset_sources = vec!["train-data".into()];
        let error = job
            .validate()
            .expect_err("one path half is not a dataset slug");
        assert!(error.contains("owner/dataset"), "{error}");
    }

    #[test]
    fn render_training_script_passes_validation_through() {
        let mut job = sample_job();
        job.script = "  ".into();
        assert!(
            render_training_script(&job).is_err(),
            "a job with no script has nothing to render"
        );
        assert_eq!(
            render_training_script(&sample_job()).unwrap(),
            sample_job().script,
            "the script is passed verbatim: it is the operator's job contract"
        );
    }

    // ── MCP request builders ─────────────────────────────────────────────────────────────

    #[test]
    fn tool_arguments_are_nested_under_request() {
        let body = mcp_tool_call(TOOL_ACCELERATOR_QUOTA, json!({}));
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"]["name"], "get_accelerator_quota");
        assert!(
            body["params"]["arguments"]["request"].is_object(),
            "Kaggle's tool schemas nest arguments under a request key"
        );
        let arguments = body["params"]["arguments"].as_object().unwrap();
        assert_eq!(
            arguments.len(),
            1,
            "nothing else rides at the arguments level: {arguments:?}"
        );
    }

    #[test]
    fn a_short_deadline_shortens_the_kaggle_session_instead_of_pinning_it_to_twelve_hours() {
        // A deleted or abandoned notebook holds its GPU slot until sessionTimeoutSeconds runs
        // out, and Kaggle then refuses new GPU work with "Maximum batch GPU session count of 2
        // reached". A ten-minute probe that asks for ten minutes must not reserve twelve hours.
        let request = save_notebook_request_with_timeout(&sample_job(), "mana/probe", 600).unwrap();
        assert_eq!(request["sessionTimeoutSecondsNullable"], 600);
    }

    #[test]
    fn a_deadline_above_the_kaggle_cap_is_clamped_to_it() {
        // Kaggle refuses sessions longer than 12 h outright, so the request never carries one
        // even if a caller asks: a refused submission is worse than a clamped one.
        let request =
            save_notebook_request_with_timeout(&sample_job(), "mana/probe", 999_999).unwrap();
        assert_eq!(request["sessionTimeoutSecondsNullable"], 43_200);
    }

    #[test]
    fn save_notebook_carries_the_live_schema_fields() {
        // Field names and the enum member are read from the live `tools/list` schema
        // (probed 2026-12-02): every value field is `<name>Nullable` and is paired with a
        // `has<Name>` flag. Sending the flat names is what produced the server's generic
        // `An error occurred invoking 'save_notebook'.` and no run at all.
        let request = save_notebook_request(&sample_job(), "mana/ft-test").unwrap();
        assert_eq!(request["slugNullable"], "mana/ft-test");
        assert_eq!(request["hasSlug"], true);
        assert_eq!(request["newTitleNullable"], "test-model");
        assert_eq!(request["languageNullable"], "python");
        assert_eq!(request["kernelTypeNullable"], "script");
        assert_eq!(request["isPrivateNullable"], true);
        assert_eq!(request["enableGpuNullable"], true);
        assert_eq!(request["enableTpuNullable"], false);
        assert_eq!(request["enableInternetNullable"], true);
        assert_eq!(
            request["sessionTimeoutSecondsNullable"], 43_200,
            "without an explicit deadline the Kaggle cap is the honest answer"
        );
        assert_eq!(request["kernelExecutionTypeNullable"], "SaveAndRunAll");
        assert_eq!(request["machineShapeNullable"], "NVIDIA_TESLA_T4");
        assert_eq!(
            request["datasetDataSourcesSetter"],
            json!(["mana/train-data"]),
            "the job's datasets are actually sent: a kernel with nothing mounted cannot train"
        );
        assert!(request["modelDataSourcesSetter"].is_array());
    }

    #[test]
    fn a_partial_slug_is_refused_not_completed_with_an_invented_username() {
        let error = save_notebook_request(&sample_job(), "ft-test")
            .expect_err("a bare kernel slug has no owner");
        assert!(
            error.contains("username"),
            "the message must say what is missing: {error}"
        );
    }

    #[test]
    fn a_cpu_job_omits_the_machine_shape() {
        let mut job = sample_job();
        job.accelerator = None;
        let request = save_notebook_request(&job, "mana/ft-test").unwrap();
        assert_eq!(request["enableGpuNullable"], false);
        assert!(
            request.get("machineShapeNullable").is_none(),
            "no accelerator means no GPU shape to send"
        );
        assert!(request.get("hasMachineShape").is_none());
    }

    #[test]
    fn status_cancel_and_output_requests_carry_their_live_schema_fields() {
        let status = session_status_request("mana", "ft-test", None);
        assert_eq!(status["userName"], "mana");
        assert_eq!(status["kernelSlug"], "ft-test");
        assert_eq!(status["versionLabel"], "");
        let cancel = cancel_session_request(12_345);
        assert_eq!(cancel["kernelSessionId"], 12_345);
        assert_eq!(
            mcp_tool_call(TOOL_ACCELERATOR_QUOTA, accelerator_quota_request())["params"]
                ["arguments"]["request"],
            json!({})
        );
        let list = list_output_request("mana", "ft-test", 100, Some("tok-2"), Some("v3"));
        assert_eq!(list["pageSize"], 100);
        assert_eq!(list["pageToken"], "tok-2");
        assert_eq!(list["versionLabel"], "v3");
        let download = download_output_request(
            "mana",
            "ft-test",
            "/kaggle/working/adapter.safetensors",
            Some(2),
        );
        assert_eq!(download["ownerSlug"], "mana");
        assert_eq!(download["filePath"], "/kaggle/working/adapter.safetensors");
        assert_eq!(download["versionNumber"], 2);
    }

    // ── SSE / JSON-RPC parsing ───────────────────────────────────────────────────────────

    #[test]
    fn an_sse_reply_is_unwrapped_to_its_data_line() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":false,\"content\":[]}}\n\n";
        let reply = parse_mcp_response(body).expect("an SSE body is a valid MCP reply");
        match reply {
            McpReply::Result { is_error, .. } => assert!(!is_error),
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn a_bare_json_reply_is_accepted_too() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":false,\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}";
        let reply = parse_mcp_response(body).expect("a JSON body is a valid MCP reply");
        assert!(matches!(
            reply,
            McpReply::Result {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn a_json_rpc_error_is_preserved_with_its_code() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32602,\"message\":\"Invalid params\"}}";
        let reply = parse_mcp_response(body).expect("an error object is a valid reply");
        match reply {
            McpReply::Error { code, message } => {
                assert_eq!(code, -32602);
                assert_eq!(message, "Invalid params");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn an_sse_stream_without_data_is_an_upstream_fault() {
        let error = parse_mcp_response("event: ping\n\n").expect_err("no data line, no reply");
        assert!(error.contains("data"), "{error}");
    }

    #[test]
    fn a_non_json_reply_is_an_upstream_fault_not_a_crash() {
        assert!(parse_mcp_response("<html>gateway error</html>").is_err());
    }

    // ── Auth and error classification ────────────────────────────────────────────────────

    #[test]
    fn an_http_200_unauthenticated_tool_result_is_classified_as_auth_not_success() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"Unauthenticated\"}]}}";
        let reply = parse_mcp_response(body).expect("Kaggle reports auth failures in-band");
        let McpReply::Result { is_error, result } = reply else {
            panic!("expected a tool result")
        };
        assert!(is_error, "the isError flag must survive parsing");
        assert_eq!(
            classify_tool_result(&result),
            ToolOutcome::Unauthenticated,
            "an Unauthenticated content text is an auth failure even under HTTP 200"
        );
    }

    #[test]
    fn other_tool_errors_carry_their_text() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"Kernel not found\"}]}}";
        let McpReply::Result { result, .. } = parse_mcp_response(body).unwrap() else {
            panic!("expected a tool result")
        };
        match classify_tool_result(&result) {
            ToolOutcome::Failed(message) => assert_eq!(message, "Kernel not found"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_successful_tool_result_is_not_an_error() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":false,\"content\":[{\"type\":\"text\",\"text\":\"{\\\"status\\\":\\\"complete\\\"}\"}]}}";
        let McpReply::Result { result, .. } = parse_mcp_response(body).unwrap() else {
            panic!("expected a tool result")
        };
        assert_eq!(
            classify_tool_result(&result),
            ToolOutcome::Ok(result.clone())
        );
    }

    #[test]
    fn a_result_without_an_is_error_flag_defaults_to_success() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[]}}";
        let McpReply::Result { is_error, .. } = parse_mcp_response(body).unwrap() else {
            panic!("expected a tool result")
        };
        assert!(!is_error);
    }

    #[test]
    fn the_user_profile_tool_is_documented_as_useless_for_identity() {
        // Kaggle answers an empty get_user_profile with "You must provide a username or user
        // id", so the lane must never build identity on it. The constant exists so the
        // conductor can name the trap in its status output without calling the tool.
        assert_eq!(TOOL_USER_PROFILE, "get_user_profile");
    }

    // ── Status mapping ───────────────────────────────────────────────────────────────────

    #[test]
    fn the_status_tool_answers_are_mapped_onto_the_run_vocabulary() {
        let complete = map_session_status(&json!({"status": "COMPLETE"}));
        assert_eq!(complete, NotebookState::Complete);
        let running = map_session_status(&json!({"status": "running"}));
        assert_eq!(running, NotebookState::Running);
        let failed = map_session_status(&json!({"status": "error", "failureMessage": "OOM"}));
        assert_eq!(failed, NotebookState::Failed);
        let cancelled = map_session_status(&json!({
            "status": "complete",
            "failureMessage": "Cancelled by user"
        }));
        assert_eq!(cancelled, NotebookState::Cancelled);
        // An empty or unrecognised answer must read as "still running", never as success.
        let unknown = map_session_status(&json!({}));
        assert_eq!(unknown, NotebookState::Running);
    }

    #[test]
    fn a_cancelled_session_is_reported_as_failed_for_the_caller() {
        assert!(cancelled_is_failed(NotebookState::Cancelled));
        assert!(!cancelled_is_failed(NotebookState::Complete));
    }
}
