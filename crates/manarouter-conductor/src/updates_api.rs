//! Opt-out release update checking and seamless installation.
//!
//! Checks the configured GitHub repository's latest release on a background interval (default
//! every hour, enabled by default and opt-out via `config.updates.enabled`). Exposes status,
//! manual check, toggle, and one-click install routes for the panel.
//!
//! Install flow:
//! 1. Download the platform release tarball (`manarouter-linux-<arch>.tar.gz`) and its `.sha256`.
//! 2. Verify the SHA-256 digest before extracting.
//! 3. Back up existing binaries, `panel/`, and `docs/` outside the active path.
//! 4. Atomically replace binaries and sync `panel/` and `docs/`.
//! 5. Restart systemd user services when managed by systemd, or trigger a graceful restart.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use mr_core::peer::is_newer_version;
use mr_core::quota::http::{QuotaHttp, QuotaRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::api::{ApiError, ApiResult};
use crate::state::AppState;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const ALLOWED_REPO: &str = "RobertoTornel/Manarouter";
/// Set while an install runs (and after one succeeds, until the restart), so two requests cannot
/// extract and replace the binaries at the same time.
static INSTALLING: AtomicBool = AtomicBool::new(false);
const MAX_RELEASE_BYTES: usize = 128 * 1024 * 1024;
const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Cached update state shared between the background checker and API handlers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub enabled: bool,
    pub repo: String,
    pub check_interval_secs: u64,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub notes: Option<String>,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub checksum_url: Option<String>,
    pub checked_at: Option<i64>,
    pub state: String,
    pub error: Option<String>,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: "RobertoTornel/Manarouter".to_owned(),
            check_interval_secs: 3600,
            current_version: CURRENT_VERSION.to_owned(),
            latest_version: None,
            update_available: false,
            release_url: None,
            notes: None,
            asset_name: None,
            asset_url: None,
            checksum_url: None,
            checked_at: None,
            state: "idle".to_owned(),
            error: None,
        }
    }
}

fn shared_status() -> &'static Arc<RwLock<UpdateStatus>> {
    static STATUS: OnceLock<Arc<RwLock<UpdateStatus>>> = OnceLock::new();
    STATUS.get_or_init(|| Arc::new(RwLock::new(UpdateStatus::default())))
}

/// Platform release asset name matching `.github/workflows/release.yml`.
pub fn platform_asset_name() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "manarouter-linux-aarch64.tar.gz",
        _ => "manarouter-linux-x86_64.tar.gz",
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/updates/status", get(get_status))
        .route("/api/updates/config", put(put_config))
        .route("/api/updates/check", post(post_check))
        .route("/api/updates/install", post(post_install))
}

async fn get_status(State(state): State<AppState>) -> ApiResult<Json<UpdateStatus>> {
    let cfg = state.current_config().await.updates.clone();
    let mut status = shared_status().read().await.clone();
    status.enabled = cfg.enabled;
    status.repo = cfg.repo;
    status.check_interval_secs = cfg.check_interval_secs;
    status.current_version = CURRENT_VERSION.to_owned();
    if !cfg.enabled {
        status.update_available = false;
    }
    Ok(Json(status))
}

#[derive(Debug, Deserialize)]
struct UpdateConfigBody {
    enabled: Option<bool>,
    repo: Option<String>,
    check_interval_secs: Option<u64>,
}

async fn put_config(
    State(state): State<AppState>,
    Json(body): Json<UpdateConfigBody>,
) -> ApiResult<Json<UpdateStatus>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if let Some(enabled) = body.enabled {
        next.updates.enabled = enabled;
    }
    if let Some(repo) = body.repo {
        let trimmed = repo.trim();
        if trimmed == ALLOWED_REPO {
            next.updates.repo = trimmed.to_owned();
        } else {
            return Err(ApiError::bad(
                "invalid_repo",
                format!("only the official repository ({ALLOWED_REPO}) is permitted"),
            ));
        }
    }
    if let Some(secs) = body.check_interval_secs {
        next.updates.check_interval_secs = secs.max(300);
    }
    let cfg = next.updates.clone();
    state.commit_locked(next).await?;
    {
        let mut status = shared_status().write().await;
        status.enabled = cfg.enabled;
        status.repo = cfg.repo;
        status.check_interval_secs = cfg.check_interval_secs;
        if !cfg.enabled {
            status.update_available = false;
        }
    }
    let snapshot = shared_status().read().await.clone();
    Ok(Json(snapshot))
}

async fn post_check(State(state): State<AppState>) -> ApiResult<Json<UpdateStatus>> {
    let status = check_once(&state).await;
    Ok(Json(status))
}

async fn post_install(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let cfg = state.current_config().await.updates.clone();
    if !cfg.enabled {
        return Err(ApiError::bad(
            "updates_disabled",
            "automatic updates are disabled in Settings",
        ));
    }
    let latest = check_once(&state).await;
    if !latest.update_available {
        return Ok(Json(json!({
            "installed": false,
            "message": format!("Already running the latest version ({CURRENT_VERSION})."),
            "status": latest,
        })));
    }
    let Some(asset_url) = latest.asset_url.clone() else {
        return Err(ApiError::bad(
            "missing_asset",
            format!(
                "release {} has no {} asset",
                latest.latest_version.as_deref().unwrap_or("unknown"),
                platform_asset_name()
            ),
        ));
    };
    let checksum_url = latest.checksum_url.clone();
    let target_version = latest
        .latest_version
        .clone()
        .unwrap_or_else(|| "latest".to_owned());

    if INSTALLING.swap(true, Ordering::SeqCst) {
        return Err(ApiError::conflict("an update is already being installed"));
    }
    {
        let mut st = shared_status().write().await;
        st.state = "installing".to_owned();
        st.error = None;
    }

    match install_release(&asset_url, checksum_url.as_deref(), &target_version).await {
        Ok(backup_dir) => {
            {
                let mut st = shared_status().write().await;
                st.state = "restarting".to_owned();
                st.error = None;
            }
            let restarted = trigger_restart(&state);
            Ok(Json(json!({
                "installed": true,
                "version": target_version,
                "backup_dir": backup_dir.to_string_lossy(),
                "restart_mode": restarted,
            })))
        }
        Err(err) => {
            INSTALLING.store(false, Ordering::SeqCst);
            {
                let mut st = shared_status().write().await;
                st.state = "error".to_owned();
                st.error = Some(err.clone());
            }
            Err(ApiError::internal(format!("update install failed: {err}")))
        }
    }
}

/// Spawn the background release checker once the conductor listener is bound.
pub fn spawn_update_checker(state: AppState) {
    tokio::spawn(async move {
        // Brief initial delay so startup stays crisp.
        tokio::time::sleep(Duration::from_secs(15)).await;
        loop {
            let cfg = state.current_config().await.updates.clone();
            if cfg.enabled {
                let _ = check_once(&state).await;
            }
            let wait = Duration::from_secs(cfg.check_interval_secs.max(300));
            tokio::time::sleep(wait).await;
        }
    });
}

async fn check_once(state: &AppState) -> UpdateStatus {
    let cfg = state.current_config().await.updates.clone();
    let mut status = shared_status().read().await.clone();
    status.enabled = cfg.enabled;
    status.repo = cfg.repo.clone();
    status.check_interval_secs = cfg.check_interval_secs;
    status.current_version = CURRENT_VERSION.to_owned();

    if !cfg.enabled {
        status.update_available = false;
        status.state = "disabled".to_owned();
        *shared_status().write().await = status.clone();
        return status;
    }

    if cfg.repo != ALLOWED_REPO {
        status.error = Some(format!(
            "refusing to check untrusted update repository `{}`; expected `{ALLOWED_REPO}`",
            cfg.repo
        ));
        status.update_available = false;
        status.state = "error".to_owned();
        *shared_status().write().await = status.clone();
        return status;
    }
    let url = format!("https://api.github.com/repos/{}/releases/latest", cfg.repo);
    let http = match crate::quota_api::shared_http() {
        Ok(h) => h,
        Err(err) => {
            status.error = Some(err.to_string());
            status.state = "error".to_owned();
            *shared_status().write().await = status.clone();
            return status;
        }
    };
    let req = QuotaRequest::get(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", format!("Manarouter/{CURRENT_VERSION}"))
        .timeout(Duration::from_secs(20));

    match http.request(req).await {
        Ok(resp) if resp.is_success() => match resp.json() {
            Ok(release) => {
                let tag = release
                    .get("tag_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let html_url = release
                    .get("html_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let body = release
                    .get("body")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let asset_name = platform_asset_name();
                let mut asset_url = None;
                let mut checksum_url = None;
                if let Some(assets) = release.get("assets").and_then(Value::as_array) {
                    for asset in assets {
                        let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
                        let dl = asset
                            .get("browser_download_url")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if name == asset_name {
                            asset_url = dl;
                        } else if name == format!("{asset_name}.sha256") {
                            checksum_url = dl;
                        }
                    }
                }
                let available = tag
                    .as_deref()
                    .is_some_and(|t| is_newer_version(CURRENT_VERSION, t));
                status.latest_version = tag;
                status.update_available = available;
                status.release_url = html_url;
                status.notes = body;
                status.asset_name = Some(asset_name.to_owned());
                status.asset_url = asset_url;
                status.checksum_url = checksum_url;
                status.checked_at = Some(mr_core::now_millis());
                status.state = if available { "available" } else { "current" }.to_owned();
                status.error = None;
            }
            Err(err) => {
                status.error = Some(format!("could not parse release JSON: {err}"));
                status.state = "error".to_owned();
            }
        },
        Ok(resp) => {
            status.error = Some(format!("GitHub releases returned HTTP {}", resp.status));
            status.state = "error".to_owned();
        }
        Err(err) => {
            status.error = Some(format!("could not reach GitHub releases: {err}"));
            status.state = "error".to_owned();
        }
    }

    *shared_status().write().await = status.clone();
    status
}

async fn install_release(
    asset_url: &str,
    checksum_url: Option<&str>,
    version: &str,
) -> Result<PathBuf, String> {
    let sha_url = checksum_url
        .ok_or_else(|| "release is missing a required .sha256 checksum asset".to_owned())?;
    let http = crate::quota_api::shared_http().map_err(|e| e.to_string())?;
    let archive_bytes = fetch_following_redirects(&http, asset_url).await?;

    let sha_bytes = fetch_following_redirects(&http, sha_url).await?;
    let expected = String::from_utf8_lossy(&sha_bytes)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("release .sha256 checksum file is malformed".to_owned());
    }
    let actual = sha256_hex(&archive_bytes);
    if !mr_core::peer::constant_time_eq(&actual, &expected) {
        return Err(format!(
            "SHA-256 mismatch for downloaded release (expected {expected}, got {actual})"
        ));
    }

    let safe_version = sanitize_version_segment(version);
    let tmp_dir = std::env::temp_dir().join(format!(
        "manarouter-update-{safe_version}-{}",
        mr_core::now_millis()
    ));
    let extract_dir = tmp_dir.join("extract");
    // Created exclusively and owner-only: the name is guessable and lives in a shared temp dir, and
    // the verified tarball is written here before `tar` reads it back.
    create_private_dir(&tmp_dir).map_err(|e| format!("could not create staging dir: {e}"))?;
    tokio::fs::create_dir(&extract_dir)
        .await
        .map_err(|e| format!("could not create staging dir: {e}"))?;
    let tarball = tmp_dir.join(platform_asset_name());
    tokio::fs::write(&tarball, &archive_bytes)
        .await
        .map_err(|e| format!("could not save release tarball: {e}"))?;

    let tarball_c = tarball.clone();
    let extract_c = extract_dir.clone();
    let status =
        tokio::task::spawn_blocking(move || -> Result<std::process::ExitStatus, String> {
            let listing = std::process::Command::new("tar")
                .args(["-tzf"])
                .arg(&tarball_c)
                .output()
                .map_err(|e| format!("failed to inspect tar archive: {e}"))?;
            if !listing.status.success() {
                return Err(format!("tar listing exited with {}", listing.status));
            }
            let text = String::from_utf8_lossy(&listing.stdout);
            for entry in text.lines() {
                if entry.starts_with('/')
                    || entry.contains('\\')
                    || entry.split('/').any(|seg| seg == "..")
                {
                    return Err(format!("refusing unsafe archive entry `{entry}`"));
                }
            }
            std::process::Command::new("tar")
                .args(["--no-same-owner", "--no-same-permissions", "-xzf"])
                .arg(&tarball_c)
                .arg("-C")
                .arg(&extract_c)
                .status()
                .map_err(|e| format!("failed to run tar: {e}"))
        })
        .await
        .map_err(|e| format!("extract task failed: {e}"))??;
    if !status.success() {
        return Err(format!("tar extraction exited with {status}"));
    }

    let current_exe = std::env::current_exe()
        .map_err(|e| format!("could not resolve current executable path: {e}"))?;
    let bin_dir = current_exe
        .parent()
        .ok_or_else(|| "executable has no parent directory".to_owned())?
        .to_path_buf();

    let backup_dir = std::env::temp_dir().join(format!(
        "manarouter-backup-before-{safe_version}-{}",
        mr_core::now_millis()
    ));
    let backup_bin = backup_dir.join("bin");
    create_private_dir(&backup_dir).map_err(|e| format!("could not create backup dir: {e}"))?;
    tokio::fs::create_dir(&backup_bin)
        .await
        .map_err(|e| format!("could not create backup dir: {e}"))?;

    for name in ["mr", "manarouter-relay", "manarouter-conductor"] {
        let dest = bin_dir.join(name);
        let src = extract_dir.join("bin").join(name);
        if dest.exists() {
            let _ = tokio::fs::copy(&dest, backup_bin.join(name)).await;
        }
        if src.exists() {
            atomic_replace(&src, &dest).await?;
        }
    }

    // Update sibling panel/ and docs/ if they sit alongside the source root or exe parent.
    if let Some(root) = find_asset_root(&bin_dir) {
        let new_panel = extract_dir.join("panel");
        if new_panel.is_dir() {
            let dst_panel = root.join("panel");
            if dst_panel.exists() {
                let _ = copy_dir_recursive(&dst_panel, &backup_dir.join("panel"));
            }
            let _ = tokio::fs::remove_dir_all(&dst_panel).await;
            copy_dir_recursive(&new_panel, &dst_panel)?;
        }
        let new_docs = extract_dir.join("docs");
        if new_docs.is_dir() {
            let dst_docs = root.join("docs");
            if dst_docs.exists() {
                let _ = copy_dir_recursive(&dst_docs, &backup_dir.join("docs"));
            }
            let _ = tokio::fs::remove_dir_all(&dst_docs).await;
            copy_dir_recursive(&new_docs, &dst_docs)?;
        }
    }

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    Ok(backup_dir)
}

/// Create `path` as a new directory only this user can enter; fails if it already exists.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

async fn atomic_replace(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = dst.with_extension("new");
    tokio::fs::copy(src, &tmp)
        .await
        .map_err(|e| format!("could not copy {} -> {}: {e}", src.display(), tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        tokio::fs::set_permissions(&tmp, perms)
            .await
            .map_err(|e| format!("could not chmod {}: {e}", tmp.display()))?;
    }
    tokio::fs::rename(&tmp, dst).await.map_err(|e| {
        format!(
            "could not rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        )
    })?;
    Ok(())
}

fn find_asset_root(bin_dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(bin_dir);
    for _ in 0..4 {
        let dir = cur?;
        if dir.join("panel").is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("could not create {}: {e}", dst.display()))?;
    for entry in
        std::fs::read_dir(src).map_err(|e| format!("could not read {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)
                .map_err(|e| format!("could not copy {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn sanitize_version_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "release".to_owned()
    } else {
        cleaned.replace("..", "_")
    }
}

fn validate_download_url(raw: &str) -> Result<(), String> {
    let parsed: axum::http::Uri = raw
        .parse()
        .map_err(|_| "invalid release download URL".to_owned())?;
    if parsed.scheme_str() != Some("https") {
        return Err("release downloads must use HTTPS".to_owned());
    }
    if parsed.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err("release download URL must not contain credentials".to_owned());
    }
    let host = parsed
        .host()
        .ok_or_else(|| "release download URL has no host".to_owned())?
        .to_ascii_lowercase();
    if !ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        return Err(format!(
            "refusing release download from untrusted host `{host}`"
        ));
    }
    Ok(())
}

async fn fetch_following_redirects(
    _http: &Arc<dyn QuotaHttp>,
    start_url: &str,
) -> Result<bytes::Bytes, String> {
    use http_body_util::BodyExt as _;
    let mut http_conn = hyper_util::client::legacy::connect::HttpConnector::new();
    http_conn.enforce_http(false);
    let _ = rustls::crypto::ring::default_provider().install_default();
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let https = hyper_rustls::HttpsConnector::from((http_conn, Arc::new(tls)));
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build::<_, http_body_util::Empty<bytes::Bytes>>(https);

    let mut url = start_url.to_owned();
    for _ in 0..6 {
        validate_download_url(&url)?;
        let req = axum::http::Request::builder()
            .method("GET")
            .uri(&url)
            .header("User-Agent", format!("Manarouter/{CURRENT_VERSION}"))
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .map_err(|e| format!("could not build download request: {e}"))?;
        let resp = tokio::time::timeout(Duration::from_secs(120), client.request(req))
            .await
            .map_err(|_| "release download timed out".to_owned())?
            .map_err(|e| format!("release download failed: {e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    format!("redirect HTTP {} missing Location header", status.as_u16())
                })?;
            url = loc.to_owned();
            continue;
        }
        if !status.is_success() {
            return Err(format!("download returned HTTP {}", status.as_u16()));
        }
        let body = http_body_util::Limited::new(resp.into_body(), MAX_RELEASE_BYTES)
            .collect()
            .await
            .map_err(|_| "downloaded release exceeded size limit or failed".to_owned())?;
        return Ok(body.to_bytes());
    }
    Err("too many redirects while downloading release".to_owned())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let out = hasher.finalize();
    let mut hex = String::with_capacity(out.len() * 2);
    for b in out {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn trigger_restart(state: &AppState) -> &'static str {
    // Attempt systemd user restart in a detached task so this HTTP response returns cleanly first.
    let has_systemd = std::env::var_os("INVOCATION_ID").is_some();
    let state_clone = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        if has_systemd {
            let _ = std::process::Command::new("systemctl")
                .args([
                    "--user",
                    "restart",
                    "manarouter-relay.service",
                    "manarouter-conductor.service",
                ])
                .status();
        } else {
            state_clone.restart.request();
        }
    });
    if has_systemd {
        "systemd"
    } else {
        "graceful"
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn sanitizes_version_and_blocks_traversal() {
        assert_eq!(sanitize_version_segment("v0.5.10"), "v0.5.10");
        assert_eq!(sanitize_version_segment("../../etc/passwd"), "__etcpasswd");
        assert_eq!(sanitize_version_segment(".."), "release");
        assert_eq!(sanitize_version_segment(""), "release");
    }

    #[test]
    fn validates_download_urls_strictly() {
        assert!(validate_download_url(
            "https://github.com/RobertoTornel/Manarouter/releases/download/v0.5.10/a.tar.gz"
        )
        .is_ok());
        assert!(validate_download_url("https://objects.githubusercontent.com/foo").is_ok());
        assert!(validate_download_url("http://github.com/foo").is_err());
        assert!(validate_download_url("https://evil.example/foo").is_err());
        assert!(validate_download_url("https://user:pass@github.com/foo").is_err());
    }
}
