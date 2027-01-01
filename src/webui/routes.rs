use crate::commands::install::fetch_published_checksum;
use axum::{Json, response::IntoResponse, extract::State, http::StatusCode};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use walkdir::WalkDir;
use uuid::Uuid;

/// Base64 (RFC 4648) of UTF-16LE — used for PowerShell `-EncodedCommand` so
/// passwords never appear in a process command line.
fn base64_utf16le(s: &str) -> String {
    let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    const TBL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TBL[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Application info for web API.
#[derive(Serialize)]
pub struct AppInfo {
    pub repo: String,
    pub name: String,
    pub version: String,
    pub install_path: String,
    pub installed_at: String,
    pub updated_at: Option<String>,
    pub status: String,
    pub update_available: bool,
    pub latest_version: Option<String>,
}

/// List all managed applications.
///
/// Returns a JSON array of all apps tracked in state.json.
pub async fn list_apps(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let mut state = app_state.state_manager.lock().await;
    state.reload().ok();
    let apps: Vec<AppInfo> = state.get().installed.values().map(|app| {
        AppInfo {
            repo: app.repo.clone(),
            name: app.repo.split('/').next_back().unwrap_or(&app.repo).to_string(),
            version: app.version.clone(),
            install_path: app.install_path.display().to_string(),
            installed_at: app.installed_at.to_rfc3339(),
            updated_at: app.updated_at.map(|dt| dt.to_rfc3339()),
            status: "Installed".to_string(),
            update_available: app.update_available,
            latest_version: app.latest_version.clone(),
        }
    }).collect();
    Json(apps)
}

/// Config info for web API.
#[derive(Serialize)]
pub struct ConfigInfo {
    pub install_dir: String,
    pub download_dir: String,
    pub shim_dir: String,
    pub parallel_downloads: usize,
    pub timeout_seconds: u64,
    pub update_check_interval_hours: u64,
    pub auto_cleanup: bool,
    pub verify_checksums: bool,
    pub download_bandwidth_limit: Option<u64>,
    pub proxy: Option<String>,
    pub http_retries: u32,
    pub http_retry_delay_ms: u64,
    pub http_retry_backoff: f64,
    pub schedule_enabled: bool,
    pub schedule_interval_hours: u64,
    pub schedule_notify_on_update: bool,
    pub schedule_run_on_startup: bool,
    pub groups: Vec<String>,
    pub token_source: String,
    /// Whether a GitHub token is configured (value itself is never exposed).
    pub has_token: bool,
    /// Whether the WebUI was started with `--auth` (drives UI field locking).
    pub auth_required: bool,
}

/// Get current configuration (token masked).
///
/// Returns the current configuration with sensitive values masked.
pub async fn get_config(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let config_manager = app_state.config_manager.lock().await;
    let config = config_manager.get();
    let token_source = config_manager.token_source().to_string();

    Json(ConfigInfo {
        install_dir: config.install_dir.display().to_string(),
        download_dir: config.download_dir.display().to_string(),
        shim_dir: config.shim_dir.display().to_string(),
        parallel_downloads: config.parallel_downloads,
        timeout_seconds: config.timeout_seconds,
        update_check_interval_hours: config.update_check_interval_hours,
        auto_cleanup: config.auto_cleanup,
        verify_checksums: config.verify_checksums,
        download_bandwidth_limit: config.download_bandwidth_limit,
        proxy: config.proxy.clone(),
        http_retries: config.http_retries,
        http_retry_delay_ms: config.http_retry_delay_ms,
        http_retry_backoff: config.http_retry_backoff,
        schedule_enabled: config.schedule.enabled,
        schedule_interval_hours: config.schedule.interval_hours,
        schedule_notify_on_update: config.schedule.notify_on_update,
        schedule_run_on_startup: config.schedule.run_on_startup,
        groups: config.groups.keys().cloned().collect(),
        token_source,
        has_token: config_manager.github_token().is_some(),
        // UI locks until sign-in only when --auth is set. A configured GitHub
        // token is an alternative Bearer credential, not a UI lock.
        auth_required: app_state.auth_enabled,
    })
}

/// Partial config update request. All fields optional — only provided fields
/// are changed.
#[derive(Deserialize, Default)]
pub struct ConfigUpdate {
    pub install_dir: Option<String>,
    pub download_dir: Option<String>,
    pub shim_dir: Option<String>,
    pub parallel_downloads: Option<usize>,
    pub timeout_seconds: Option<u64>,
    pub update_check_interval_hours: Option<u64>,
    pub auto_cleanup: Option<bool>,
    pub verify_checksums: Option<bool>,
    pub proxy: Option<Option<String>>,
    pub download_bandwidth_limit: Option<Option<u64>>,
    pub http_retries: Option<u32>,
    pub http_retry_delay_ms: Option<u64>,
    pub http_retry_backoff: Option<f64>,
    pub schedule_enabled: Option<bool>,
    pub schedule_interval_hours: Option<u64>,
    pub schedule_notify_on_update: Option<bool>,
    pub schedule_run_on_startup: Option<bool>,
}

/// Update configuration values. Requires auth when --auth is set.
pub async fn put_config(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(payload): Json<ConfigUpdate>,
) -> impl IntoResponse {
    // Clone the config manager handle.
    let config_manager = app_state.config_manager.clone();
    {
        let mut cm = config_manager.lock().await;
        let config = cm.get_mut();

        if let Some(v) = payload.install_dir {
            config.install_dir = std::path::PathBuf::from(v);
        }
        if let Some(v) = payload.download_dir {
            config.download_dir = std::path::PathBuf::from(v);
        }
        if let Some(v) = payload.shim_dir {
            config.shim_dir = std::path::PathBuf::from(v);
        }
        if let Some(v) = payload.parallel_downloads {
            config.parallel_downloads = v;
        }
        if let Some(v) = payload.timeout_seconds {
            config.timeout_seconds = v;
        }
        if let Some(v) = payload.update_check_interval_hours {
            config.update_check_interval_hours = v;
        }
        if let Some(v) = payload.auto_cleanup {
            config.auto_cleanup = v;
        }
        if let Some(v) = payload.verify_checksums {
            config.verify_checksums = v;
        }
        if let Some(v) = payload.proxy {
            config.proxy = v;
        }
        if let Some(v) = payload.download_bandwidth_limit {
            config.download_bandwidth_limit = v;
        }
        if let Some(v) = payload.http_retries {
            config.http_retries = v;
        }
        if let Some(v) = payload.http_retry_delay_ms {
            config.http_retry_delay_ms = v;
        }
        if let Some(v) = payload.http_retry_backoff {
            config.http_retry_backoff = v;
        }
        if let Some(v) = payload.schedule_enabled {
            config.schedule.enabled = v;
        }
        if let Some(v) = payload.schedule_interval_hours {
            config.schedule.interval_hours = v;
        }
        if let Some(v) = payload.schedule_notify_on_update {
            config.schedule.notify_on_update = v;
        }
        if let Some(v) = payload.schedule_run_on_startup {
            config.schedule.run_on_startup = v;
        }
        // Hold the lock across mutate+save so a concurrent request cannot
        // overwrite this request's changes between unlock and save.
        if let Err(e) = cm.save() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": format!("Failed to save config: {e}")
            }))).into_response();
        }
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "updated"}))).into_response()
}

/// Set the GitHub token. Stored in OS credential store when available,
/// otherwise in config.toml. Requires auth when --auth is set.
#[derive(Deserialize)]
pub struct TokenSet {
    pub token: String,
}

pub async fn post_github_token(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(payload): Json<TokenSet>,
) -> impl IntoResponse {
    let token = payload.token;
    let mut config_manager = app_state.config_manager.lock().await;

    let stored = crate::core::credentials::store_token(&token).unwrap_or(false);
    if stored {
        // Credential store succeeded - clear any plaintext token from config
        // to prevent the token from being exposed in config.toml backups or
        // accidental pastes.
        config_manager.get_mut().github_token = None;
        let _ = config_manager.save();
    } else {
        // Credential store unavailable (non-Windows or keyring disabled) -
        // fall back to config file. This is the only time we write plaintext.
        config_manager.get_mut().github_token = Some(token);
        if let Err(e) = config_manager.save() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": format!("Failed to save token: {e}")
            }))).into_response();
        }
    }

    (StatusCode::OK, Json(serde_json::json!({
        "status": "token_set",
        "source": if stored { "credential_store" } else { "config_file" }
    }))).into_response()
}

/// Remove the GitHub token. Requires auth when --auth is set.
pub async fn delete_github_token(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let _removed = crate::core::credentials::delete_token();
    let mut config_manager = app_state.config_manager.lock().await;
    config_manager.get_mut().github_token = None;
    let _ = config_manager.save();

    (StatusCode::OK, Json(serde_json::json!({"status": "token_removed"}))).into_response()
}

/// Add an app/repo to management. Requires auth when --auth is set.
#[derive(Deserialize)]
pub struct AppAdd {
    pub repo: String,
    #[serde(default = "default_add_type")]
    #[allow(dead_code)]
    pub add_type: String,
    #[serde(default)]
    pub install_path: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

fn default_add_type() -> String { "github".to_string() }

/// Body for scanning a folder for executables.
#[derive(Deserialize)]
pub struct ScanFolderBody {
    pub path: String,
}

/// Scan a folder for executable files. Returns a list of {name, path}.
pub async fn scan_folder(
    Json(body): Json<ScanFolderBody>,
) -> impl IntoResponse {
    let folder_path = PathBuf::from(&body.path);

    // Canonicalize to resolve symlinks and .. components.
    let canonical = match folder_path.canonicalize() {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "Cannot resolve path"})),
            )
                .into_response();
        }
    };

    // Safety: refuse to scan drive roots (parent is empty).
    if canonical.parent().is_none() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Path not allowed for scanning"})),
        )
            .into_response();
    }

    if !canonical.exists() || !canonical.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Not a valid directory"})),
        )
            .into_response();
    }

    let mut executables: Vec<serde_json::Value> = Vec::new();
    for entry in WalkDir::new(&canonical).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_exe = path.extension().map(|e| e == "exe").unwrap_or(false);
        if !is_exe {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        executables.push(serde_json::json!({
            "name": name,
            "path": path.display().to_string(),
        }));
    }
    Json(executables).into_response()
}

/// Add an app/repo to management. Requires auth when --auth is set.
pub async fn post_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(payload): Json<AppAdd>,
) -> impl IntoResponse {
    let repo = payload.repo;
    let add_type = payload.add_type.clone();
    let install_path = payload.install_path.clone();
    let version = payload.version.clone();
    let mut state_manager = app_state.state_manager.lock().await;

    // Check if already managed
    if state_manager.get_installed(&repo).is_some() {
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "error": format!("{repo} is already managed")
        }))).into_response();
    }

    // For folder adds, repo is the exe name and install_path is the exe path.
    // Use file time instead of "just now", skip registry detection (no registry entry for portable apps).
    if add_type == "folder" {
        let install_dir = install_path
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        let installed_at = if install_dir.exists() {
            crate::commands::add::file_time(&install_dir)
        } else {
            chrono::Utc::now()
        };
        let installed = crate::core::state::InstalledRepo {
            repo: repo.clone(),
            version: version.unwrap_or_else(|| "unknown".to_string()),
            install_path: install_dir,
            installed_at,
            updated_at: None,
            checksum: None,
            metadata: serde_json::Value::Null,
            previous_version: None,
            previous_install_path: None,
            dependencies: Vec::new(),
            is_dependency: false,
            uninstaller: None,
            is_folder_app: true,
            ..Default::default()
        };
        state_manager.add_installed(installed);

        if let Err(e) = state_manager.save() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": format!("Failed to save state: {e}")
            }))).into_response();
        }

        return (StatusCode::OK, Json(serde_json::json!({"status": "added", "repo": repo})))
            .into_response();
    }

    // Add as installed with placeholder data - user will need to install via CLI
    let installed = crate::core::state::InstalledRepo {
        repo: repo.clone(),
        version: "0.0.0".to_string(),
        install_path: std::path::PathBuf::new(),
        installed_at: chrono::Utc::now(),
        updated_at: None,
        checksum: None,
        metadata: serde_json::Value::Null,
        previous_version: None,
        previous_install_path: None,
        dependencies: Vec::new(),
        is_dependency: false,
        uninstaller: None,
        ..Default::default()
    };
    state_manager.add_installed(installed);

    if let Err(e) = state_manager.save() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": format!("Failed to save state: {e}")
        }))).into_response();
    }

    // Detect installed software from the Windows uninstall registry so the
    // WebUI shows the real version and install path instead of placeholders.
    // Best-effort: if no registry entry matches, we keep the placeholder data.
    let detected = crate::core::winreg::scan_uninstall_entries()
        .iter()
        .find_map(|e| {
            crate::core::winreg::find_entry_for_repo(
                std::slice::from_ref(e),
                &repo,
                None,
            ).map(|found| (e.clone(), found.clone()))
        });
    if let Some((entry, found)) = detected {
        let mut corrected = state_manager.get_installed(&repo).cloned().unwrap_or_default();
        corrected.version = if found.display_version.is_empty() {
            corrected.version
        } else {
            found.display_version.clone()
        };
        corrected.install_path = found.install_dir().unwrap_or_default();
        corrected.uninstaller = Some(entry.uninstall_string.clone());
        state_manager.add_installed(corrected);
        let _ = state_manager.save();
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "added", "repo": repo})))
        .into_response()
}

/// Scan for unmanaged installed software and find candidate GitHub repos.
/// Returns a list of CandidateInfo — one per unmanaged app with candidate repos.
pub async fn candidates(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let cm = app_state.config_manager.lock().await;
    let rc = crate::utils::retry::RetryConfig::from_config(&cm);
    let sm = app_state.state_manager.lock().await;
    let result = crate::commands::check::scan_candidates(&cm, &sm, &rc).await;
    match result {
        Ok(candidates) => (StatusCode::OK, Json(candidates)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": format!("{e:#}")
        }))).into_response(),
    }
}

/// Remove an app/repo from management. Requires auth when --auth is set.
pub async fn delete_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    axum::extract::Path(repo): axum::extract::Path<String>,
    axum::extract::Query(purge_opt): axum::extract::Query<PurgeOpt>,
) -> impl IntoResponse {
    let purge = purge_opt.purge;
    // Catch-all path includes a leading '/', strip it.
    let repo = repo.strip_prefix('/').unwrap_or(&repo);
    let mut state_manager = app_state.state_manager.lock().await;
    let removed = state_manager.remove_installed(repo);

    if removed.is_none() {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({
            "error": format!("{repo} is not managed")
        }))).into_response();
    }

    if purge {
        // Also remove downloaded asset files for this repo from the download folder.
        let config = app_state.config_manager.lock().await;
        let download_dir = config.get().download_dir.clone();
        drop(config);
        purge_repo_downloads(&download_dir, repo);
    }

    if let Err(e) = state_manager.save() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": format!("Failed to save state: {e}")
        }))).into_response();
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "removed", "repo": repo}))).into_response()
}

#[derive(Deserialize)]
pub struct PurgeOpt {
    #[serde(default)]
    pub purge: bool,
}

/// Remove downloaded files from `download_dir` whose name starts with the
/// repo-derived slug or short name. Uses `starts_with` (not `contains`) so
/// unrelated files like `my-repo-tool.exe` are not accidentally deleted.
/// Best-effort: ignores missing dirs and individual file-delete errors.
fn purge_repo_downloads(download_dir: &std::path::Path, repo: &str) {
    let repo_slug = repo.replace('/', "_");
    let short_name = repo.split('/').next_back().unwrap_or(repo);
    if !download_dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(download_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with(&repo_slug) || name.starts_with(short_name) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// Add a manifest source. Requires auth when --auth is set.
#[derive(Deserialize)]
pub struct SourceAdd {
    pub name: String,
    pub url: String,
}

pub async fn post_source(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(payload): Json<SourceAdd>,
) -> impl IntoResponse {
    let mut config_manager = app_state.config_manager.lock().await;
    let config = config_manager.get_mut();

    // Check for duplicate name
    if config.manifest_sources.iter().any(|s| s.name == payload.name) {
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "error": format!("Source '{}' already exists", payload.name)
        }))).into_response();
    }

    let src = crate::core::config::ManifestSource {
        name: payload.name.clone(),
        url: payload.url.clone(),
        enabled: true,
        headers: HashMap::new(),
        src_type: "github".to_string(),
        hooks: HashMap::new(),
        priority: None,
        auto_sync: false,
        registry_type: "github".to_string(),
        package_name: None,
    };
    config.manifest_sources.push(src);

    if let Err(e) = config_manager.save() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": format!("Failed to save config: {e}")
        }))).into_response();
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "added", "name": payload.name}))).into_response()
}

/// Remove a manifest source. Requires auth when --auth is set.
pub async fn delete_source(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> impl IntoResponse {
    // Catch-all path includes a leading '/', strip it.
    let name = name.strip_prefix('/').unwrap_or(&name);
    let mut config_manager = app_state.config_manager.lock().await;
    let config = config_manager.get_mut();
    let len_before = config.manifest_sources.len();
    config.manifest_sources.retain(|s| s.name != name);

    if config.manifest_sources.len() == len_before {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({
            "error": format!("Source '{name}' not found")
        }))).into_response();
    }

    if let Err(e) = config_manager.save() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": format!("Failed to save config: {e}")
        }))).into_response();
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "removed", "name": name}))).into_response()
}

/// List manifest sources.
pub async fn list_sources(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let config_manager = app_state.config_manager.lock().await;
    let config = config_manager.get();
    let sources: Vec<serde_json::Value> = config.manifest_sources.iter().map(|s| {
        serde_json::json!({
            "name": s.name,
            "url": s.url,
            "enabled": s.enabled,
            "src_type": s.src_type,
            "registry_type": s.registry_type,
            "package_name": s.package_name,
        })
    }).collect();
    Json(sources)
}

/// Export the full state as JSON (same shape as `ohub state export`).
pub async fn export_state(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let state_manager = app_state.state_manager.lock().await;
    match serde_json::to_value(state_manager.get()) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))).into_response(),
    }
}

/// Tail of the schedule log (`<data_dir>/obtainhub/schedule.log`).
pub async fn tail_logs(
    State(_app_state): State<std::sync::Arc<crate::webui::AppState>>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let lines: usize = q.get("lines").and_then(|v| v.parse().ok()).unwrap_or(100).min(2000);
    let mut path = dirs::data_dir().unwrap_or_else(std::env::temp_dir);
    path.push("obtainhub");
    path.push("schedule.log");
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let tail: Vec<String> = content.lines().rev().take(lines).collect::<Vec<_>>().into_iter().rev().map(|s| s.to_string()).collect();
            Json(serde_json::json!({"path": path.display().to_string(), "lines": tail}))
        }
        Err(_) => Json(serde_json::json!({"path": path.display().to_string(), "lines": Vec::<String>::new()}))
    }
}

// ---------- GitHub search ----------

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub min_stars: u32,
    #[serde(default)]
    pub active_only: bool,
}

fn default_search_limit() -> usize {
    20
}

#[derive(Serialize, Deserialize)]
pub struct RepoItem {
    pub full_name: String,
    pub description: Option<String>,
    pub stargazers_count: u32,
    pub language: Option<String>,
    pub updated_at: String,
    pub published_at: Option<String>,
    pub html_url: String,
}

/// Search GitHub repositories. Requires auth when --auth is set.
pub async fn search_repos(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    axum::extract::Query(query): axum::extract::Query<SearchQuery>,
) -> impl IntoResponse {
    let (token, timeout) = {
        let cm = app_state.config_manager.lock().await;
        (cm.github_token(), cm.get().timeout_seconds)
    };

    let mut url = format!(
        "https://api.github.com/search/repositories?q={}&per_page={}&page=1&sort=best-match&order=desc",
        urlencoding::encode(&query.q),
        query.limit.clamp(1, 50)
    );
    if query.min_stars > 0 {
        url.push_str(&format!("+stars:>={}", query.min_stars));
    }
    if query.active_only {
        let year_ago = chrono::Utc::now() - chrono::Duration::days(365);
        url.push_str(&format!("+pushed:>={}", year_ago.format("%Y-%m-%d")));
    }

    let token_clone = token;
    let mut req = minreq::get(&url).with_header("User-Agent", crate::core::USER_AGENT);
    if let Some(t) = &token_clone {
        req = req.with_header("Authorization", format!("Bearer {t}"));
    }

    #[derive(Deserialize)]
    struct SearchResponse {
        items: Vec<RepoItem>,
    }

    match req.with_timeout(timeout).send() {
        Ok(resp) if resp.status_code == 200 => match resp.json::<SearchResponse>() {
            Ok(r) => {
                // Fetch published_at from releases API for each item
                // (search API returns pushed_at = last commit, not release publish time)
                let mut items_with_published = Vec::new();
                for item in r.items {
                    let published_at =
                        fetch_latest_release_published_at(&item.full_name, token_clone.as_deref(), timeout).await;
                    items_with_published.push(RepoItem {
                        full_name: item.full_name,
                        description: item.description,
                        stargazers_count: item.stargazers_count,
                        language: item.language,
                        updated_at: item.updated_at,
                        published_at: Some(published_at),
                        html_url: item.html_url,
                    });
                }
                Json(items_with_published).into_response()
            }
            Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("Bad GitHub response: {e}")}))).into_response(),
        },
        Ok(resp) if resp.status_code == 403 => (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error": "GitHub API rate limited. Add a GitHub token in Configuration → GitHub Token."}))).into_response(),
        Ok(resp) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("GitHub API returned {}", resp.status_code)}))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("Search failed: {e}")}))).into_response(),
    }
}

/// Fetch the `published_at` timestamp from the latest release of a GitHub repo.
/// Falls back to the search result's `updated_at` if the release fetch fails.
async fn fetch_latest_release_published_at(
    full_name: &str,
    token: Option<&str>,
    timeout: u64,
) -> String {
    let url = format!("https://api.github.com/repos/{}/releases/latest", full_name);
    let token_clone = token;
    let mut req = minreq::get(&url).with_header("User-Agent", crate::core::USER_AGENT);
    if let Some(t) = &token_clone {
        req = req.with_header("Authorization", format!("Bearer {t}"));
    }
    match req.with_timeout(timeout).send() {
        Ok(resp) if resp.status_code == 200 => {
            #[derive(Deserialize)]
            struct Release {
                published_at: String,
            }
            match resp.json::<Release>() {
                Ok(r) => r.published_at,
                Err(_) => String::new(),
            }
        }
        _ => String::new(),
    }
}

/// Open a native folder picker dialog and return the selected path.
/// Used for Install Dir / Download Dir / Shim Dir "Open and select" buttons.
/// Windows only. Runs the PowerShell dialog with a timeout to prevent
/// indefinite blocking if the dialog appears behind other windows.
pub async fn browse_folder(
    State(_app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(_body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if !cfg!(windows) {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({"error": "folder picker available on Windows only"})),
        )
            .into_response();
    }

    // Use a timeout to prevent the dialog from blocking forever if it appears
    // behind other windows. The dialog is also set to be topmost so it appears
    // above the browser.
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$fb = New-Object System.Windows.Forms.FolderBrowserDialog
$fb.Description = "Select a folder"
$fb.ShowNewFolderButton = $true
$fb.RootFolder = [System.Environment+SpecialFolder]::MyComputer

# Create a hidden form to own the dialog and keep it on top
$form = New-Object System.Windows.Forms.Form
$form.TopMost = $true
$form.ShowInTaskbar = $false
$form.WindowState = [System.Windows.Forms.FormWindowState]::Minimized
$form.Show()
$form.Hide()

$result = $fb.ShowDialog($form)
if ($result -eq [System.Windows.Forms.DialogResult]::OK) { $fb.SelectedPath } else { exit 1 }
"#;

    // Run with a 60-second timeout to prevent indefinite blocking
    let timeout = std::time::Duration::from_secs(60);
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || {
        run_ps(script)
    })).await {
        Ok(Ok(PsResult::Ok(path))) => {
            if path.is_empty() {
                (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "No folder selected"})))
                    .into_response()
            } else {
                (StatusCode::OK, Json(serde_json::json!({"path": path}))).into_response()
            }
        }
        Ok(Ok(PsResult::Rejected)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Folder picker was cancelled or failed"})),
        )
            .into_response(),
        Ok(Ok(PsResult::NotFound)) => (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({"error": "PowerShell not available"})),
        )
            .into_response(),
        Ok(Err(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Failed to run folder picker"})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            Json(serde_json::json!({"error": "Folder picker timed out after 60 seconds"})),
        )
            .into_response(),
    }
}

/// Windows only. Opens a folder path in Windows File Explorer.
pub async fn open_folder(
    State(_app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if !cfg!(windows) {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({"error": "open folder available on Windows only"})),
        )
            .into_response();
    }

    let path = body["path"].as_str().unwrap_or("");
    if path.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "no path provided"})),
        )
            .into_response();
    }

    let path = path.to_string();
    match std::process::Command::new("explorer.exe")
        .arg(&path)
        .spawn()
    {
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({"opened": true, "path": path})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("failed to open folder: {e}")})),
        )
            .into_response(),
    }
}

// ---------- App actions (same engines as the CLI commands) ----------

#[derive(Deserialize)]
pub struct AppAction {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub purge: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub candidates: bool,
    #[serde(default)]
    pub reset: bool,
    /// Install path detected from Windows registry scan (Detect Installed → Add)
    #[serde(default)]
    pub install_path: Option<String>,
    /// Version detected from Windows registry scan (Detect Installed → Add)
    #[serde(default)]
    pub version: Option<String>,
    /// Run uninstaller interactively (user sees the UI, can cancel)
    #[serde(default)]
    pub interactive: bool,
    /// Specific asset name to install (when release has multiple assets)
    #[serde(default)]
    pub asset: Option<String>,
    /// Target architecture: x64, arm64, x86 (default: Auto)
    #[serde(default)]
    pub arch: Option<String>,
}

/// Parse optional arch string from WebUI payload. Defaults to Auto.
fn parse_arch(arch: Option<&str>) -> crate::cli::Arch {
    let lowered = arch.map(|s| s.to_lowercase());
    match lowered.as_deref() {
        Some("x64") => crate::cli::Arch::X64,
        Some("arm64") => crate::cli::Arch::Arm64,
        Some("x86") => crate::cli::Arch::X86,
        _ => crate::cli::Arch::Auto,
    }
}

fn action_result(result: anyhow::Result<()>) -> axum::response::Response {
    match result {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": format!("{e:#}")}))).into_response(),
    }
}

/// Install a repository (same engine as `ohub install`). Protected.
/// Creates a background download job so the frontend can track progress.
pub async fn install_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<AppAction>,
) -> impl IntoResponse {
    let repo = body.repo.clone();
    let asset_name = body.asset.clone();
    let requested_version = body.version.clone();
    let use_prerelease = body.prerelease;
    let arch = parse_arch(body.arch.as_deref());

    let (token, download_dir, install_dir) = {
        let cm = app_state.config_manager.lock().await;
        let c = cm.get();
        (cm.github_token(), c.download_dir.clone(), c.install_dir.clone())
    };

    // Fetch release info to determine the asset and download URL
    let cm_guard = app_state.config_manager.lock().await;
    let _rc = crate::utils::retry::RetryConfig::from_config(&cm_guard);
    let token_clone = cm_guard.github_token();
    drop(cm_guard);

    let registry = crate::core::registries::Registry::GitHub(
        crate::core::registries::GitHubRegistry::new(),
    );
    let release_result = if let Some(version) = &requested_version {
        registry.fetch_release_by_tag(&repo, version, token_clone.as_deref()).await
    } else if use_prerelease {
        registry.fetch_latest_release_including_prerelease(&repo, token_clone.as_deref()).await
    } else {
        registry.fetch_latest_release(&repo, token_clone.as_deref()).await
    };
    let registry_release = match release_result {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({"error": format!("Failed to fetch release for {repo}: {e}")})),
            ).into_response();
        }
    };

    // Convert RegistryRelease -> install::GitHubRelease
    let release = crate::commands::install::GitHubRelease {
        tag_name: registry_release.tag_name.clone(),
        name: registry_release.name.clone(),
        prerelease: registry_release.prerelease,
        draft: registry_release.draft,
        assets: registry_release.assets.into_iter().map(|a| crate::commands::install::GitHubAsset {
            name: a.name,
            browser_download_url: a.browser_download_url,
            size: a.size,
            content_type: a.content_type,
        }).collect(),
        zipball_url: registry_release.zipball_url,
        tarball_url: registry_release.tarball_url,
    };

    // Select asset
    let asset = if let Some(name) = &asset_name {
        release
            .assets
            .iter()
            .find(|a| a.name == *name)
            .cloned()
    } else {
        match crate::commands::install::select_asset(&release, &arch, None, true) {
            Ok(a) => Some(a),
            Err(_) => None,
        }
    };

    let asset = match asset {
        Some(a) => a,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "No installable asset found in release"})),
            )
                .into_response();
        }
    };

    let download_url = asset.browser_download_url.clone();
    let download_path = download_dir.join(&asset.name);
    let release_tag_name = release.tag_name.clone();
    std::fs::create_dir_all(&download_dir).ok();
    // Remove any stale .part file from a previously interrupted download so
    // we don't append to it and corrupt the new download.
    let _ = std::fs::remove_file(download_path.with_extension("part"));

    let job_id = Uuid::new_v4().to_string();
    let downloads = app_state.downloads.clone();

    let token_for_spawn = token.clone();
    let job_id_clone = job_id.clone();
    let repo_clone = repo.clone();
    let asset_clone = asset.clone();
    let asset_name_for_response = asset.name.clone();
    let release_tag_name_clone = release_tag_name.clone();

    // Create the download job in the registry so the frontend can poll progress
    {
        let mut map = downloads.lock().unwrap();
        map.insert(job_id.clone(), crate::webui::downloads::DownloadJob {
            id: job_id.clone(),
            url: download_url.clone(),
            label: asset.name.clone(),
            dest: download_path.display().to_string(),
            total: 0,
            downloaded: 0,
            status: "starting".to_string(),
            speed: None,
            eta: None,
            error: None,
            cancel: Arc::new(AtomicBool::new(false)),
            token: token_for_spawn.clone(),
        });
    }

    let downloads_clone = downloads.clone();
    let state_manager = app_state.state_manager.clone();
    let config_manager = app_state.config_manager.clone();
    let install_dir_clone = install_dir.clone();
    let custom_path = body.install_path.clone();

    tokio::spawn(async move {
        // --- Download phase ---
        {
            let mut map = downloads_clone.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id_clone) {
                job.status = "downloading".to_string();
            }
        }

        // Run the chunked download (updates the registry with progress).
        // Each chunk request has a 30s timeout; retries use exponential backoff.
        // Pass the known asset size to avoid probing.
        let cancel = {
            let map = downloads_clone.lock().unwrap();
            map.get(&job_id_clone).map(|j| j.cancel.clone()).unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
        };
        crate::webui::downloads::run_download_with_size(
            downloads_clone.clone(),
            job_id_clone.clone(),
            download_url.clone(),
            download_path.clone(),
            token_for_spawn.clone(),
            cancel,
            None,
            Some(config_manager.lock().await.get().timeout_seconds),
            // overall timeout from config — slow connections can still be cancelled via Cancel button
            Some(asset.size), // known asset size from GitHub API
            0, // resume_from: start from beginning
        );

        // Check if download succeeded before proceeding to install.
        let download_ok = {
            let map = downloads_clone.lock().unwrap();
            map.get(&job_id_clone).map(|j| j.status == "completed").unwrap_or(false)
        };
        if !download_ok {
            // Download failed; error already recorded in job status.
            return;
        }

        // Verify downloaded file size matches expected asset size (catches incomplete downloads)
        let expected_size = asset.size;
        let asset_name = asset.name.clone();
        if expected_size > 0 {
            let actual_size = std::fs::metadata(&download_path).map(|m| m.len()).unwrap_or(0);
            if actual_size != expected_size {
                let err_msg = format!(
                    "Download failed: {} wrote {} bytes, expected {}",
                    asset_name, actual_size, expected_size
                );
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                let mut map = downloads_clone.lock().unwrap();
                if let Some(job) = map.get_mut(&job_id_clone) {
                    job.error = Some(err_msg);
                }
                return;
            }
        }

        // Verify checksum if enabled — fail closed when no digest is available,
        // matching the CLI's behavior in `ohub install`.
        let cm_guard_checksum = app_state.config_manager.lock().await;
        let should_verify = cm_guard_checksum.get().verify_checksums;
        drop(cm_guard_checksum);

        if should_verify {
            let release_for_checksum = crate::commands::install::GitHubRelease {
                tag_name: release_tag_name.clone(),
                name: release.name.clone(),
                prerelease: release.prerelease,
                draft: release.draft,
                assets: release.assets.iter().map(|a| crate::commands::install::GitHubAsset {
                    name: a.name.clone(),
                    browser_download_url: a.browser_download_url.clone(),
                    size: a.size,
                    content_type: a.content_type.clone(),
                }).collect(),
                zipball_url: release.zipball_url.clone(),
                tarball_url: release.tarball_url.clone(),
            };
            let expected_hash = match fetch_published_checksum(&release_for_checksum, &asset_name, token_for_spawn.as_deref()).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    let err_msg = format!(
                        "Checksum verification enabled but no checksum available for {}",
                        asset_name
                    );
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
                Err(e) => {
                    let err_msg = format!("Failed to fetch checksum: {e}");
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
            };
            let actual_bytes = match std::fs::read(&download_path) {
                Ok(b) => b,
                Err(e) => {
                    let err_msg = format!("Failed to read downloaded file: {e}");
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
            };
            let actual_hash = crate::core::assets::calculate_sha256_bytes(&actual_bytes);
            if !expected_hash.eq_ignore_ascii_case(&actual_hash) {
                let err_msg = format!("Checksum mismatch for {asset_name}");
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                let mut map = downloads_clone.lock().unwrap();
                if let Some(job) = map.get_mut(&job_id_clone) {
                    job.error = Some(err_msg);
                }
                return;
            }
        }

        // --- Install phase ---
        {
            let mut map = downloads_clone.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id_clone) {
                job.status = "installing".to_string();
            }
        }

        // Standardized lock order: config_manager first, then state_manager,
        // to match install_app and avoid deadlock.
        let cm_guard = config_manager.lock().await;
        let _rc = crate::utils::retry::RetryConfig::from_config(&cm_guard);
        drop(cm_guard);

        let mut sm = state_manager.lock().await;
        let is_folder_app = sm.get_installed(&repo_clone)
            .map(|e| {
                // Explicit flag takes precedence; fall back to install_path
                // being a file for backwards compatibility with old state.
                e.is_folder_app
                    || PathBuf::from(&e.install_path).is_file()
            })
            .unwrap_or(false);

        let result = if is_folder_app {
            // Derive the real install directory from the existing entry's
            // install_path (folder apps update in place), not config.install_dir/repo.
            let real_install_dir = sm.get_installed(&repo_clone)
                .map(|e| {
                    let entry_path = PathBuf::from(&e.install_path);
                    if entry_path.is_file() {
                        entry_path.parent().unwrap_or(&entry_path).to_path_buf()
                    } else if entry_path.is_dir() {
                        entry_path
                    } else {
                        install_dir_clone.join(&repo_clone)
                    }
                })
                .unwrap_or_else(|| install_dir_clone.join(&repo_clone));
            crate::commands::update::install_folder_app(
                &repo_clone,
                &crate::core::normalize_version(&release_tag_name_clone),
                &download_path,
                &real_install_dir,
                &mut sm,
                None,
                true, // quiet
            ).await
        } else {
            // state_manager is held (sm). config_manager lock needed briefly
            // inside execute, but execute takes &ConfigManager — release state
            // first to avoid holding both simultaneously.
            let cm = config_manager.clone();
            drop(sm);
            let cm_guard = cm.lock().await;
            let mut sm = state_manager.lock().await;
            let _rc2 = crate::utils::retry::RetryConfig::from_config(&cm_guard);
            crate::commands::install::execute(
                crate::cli::InstallArgs {
                    repo: repo_clone.clone(),
                    version: None,
                    tag: Some(release_tag_name_clone.clone()),
                    prerelease: false,
                    force: false,
                    download_only: false,
                    skip_deps: false,
                    timeout: None,
                    arch,
                    yes: true,
                    reset: false,
                    interactive: false,
                    dry_run: false,
                    file: None,
                    url: None,
                    asset: Some(asset_clone.name.clone()),
                    dependencies: Vec::new(),
                },
                &cm_guard,
                &mut sm,
                &_rc2,
                custom_path.as_deref().map(std::path::PathBuf::from).as_deref(),
            ).await
        };

        match result {
            Ok(()) => {
                update_job_status(&downloads_clone, &job_id_clone, "completed", None);
            }
            Err(e) => {
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(format!("{e:#}")));
            }
        }
    });

    (StatusCode::ACCEPTED, Json(serde_json::json!({
        "job_id": job_id,
        "status": "started",
        "repo": repo,
        "asset": asset_name_for_response,
    }))).into_response()
}

/// List available release assets for a repo, so the user can pick one to install.
/// Query: ?repo=owner/repo
/// Returns empty asset list for non-GitHub repo names (e.g. folder-added apps).
pub async fn list_assets(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let repo = match params.get("repo") {
        Some(r) if !r.is_empty() => r.clone(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "repo query parameter required"})),
            )
                .into_response()
        }
    };
    // Non-GitHub repo names (no '/') have no release assets — return empty.
    if !repo.contains('/') {
        return (StatusCode::OK, Json(serde_json::json!({"repo": repo, "assets": []}))).into_response();
    }
    let token = None;
    let registry = crate::core::registries::Registry::GitHub(
        crate::core::registries::GitHubRegistry::new(),
    );
    match crate::core::registries::Registry::fetch_latest_release(&registry, &repo, token).await {
        Ok(release) => {
            let assets: Vec<serde_json::Value> = release
                .assets
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "name": a.name,
                        "url": a.browser_download_url,
                        "size": a.size,
                        "content_type": a.content_type,
                    })
                })
                .collect();
            (StatusCode::OK, Json(serde_json::json!({"repo": repo, "assets": assets}))).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("Failed to fetch release for {repo}: {e}")})),
        )
            .into_response(),
    }
}

/// Link a GitHub repository to an existing managed app (e.g. a folder-added app).
/// Body: { repo: "current name/exe", github_repo: "owner/repo" }
/// Updates the app's repo field in state so check/update can find GitHub releases.
#[derive(Deserialize)]
pub struct LinkRepo {
    pub repo: String,
    pub github_repo: String,
}

pub async fn link_repo(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<LinkRepo>,
) -> impl IntoResponse {
    let mut state_manager = app_state.state_manager.lock().await;
    // The app must already be managed under its current name.
    let existing_entry = match state_manager.get_installed(&body.repo) {
        Some(e) => e.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("'{}' is not managed", body.repo)})),
            )
                .into_response();
        }
    };
    // Validate github_repo format: exactly one slash, non-empty segments.
    let parts: Vec<&str> = body.github_repo.split('/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "github_repo must be in owner/repo format"})),
        )
            .into_response();
    }
    // Collision check: the target GitHub repo key must not already be taken.
    if state_manager.get_installed(&body.github_repo).is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("GitHub repo '{}' is already managed by another app", body.github_repo)})),
        )
            .into_response();
    }
    // Remove old entry (keyed by current repo name), re-add under GitHub repo name.
    state_manager.remove_installed(&body.repo);
    let mut entry = existing_entry.clone();
    entry.repo = body.github_repo.clone();
    state_manager.add_installed(entry);
    if let Err(e) = state_manager.save() {
        // Rollback: remove the new key from memory, restore old entry.
        state_manager.remove_installed(&body.github_repo);
        state_manager.add_installed(existing_entry.clone());
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save state: {e}")})),
        )
            .into_response();
    }
    (StatusCode::OK, Json(serde_json::json!({
        "status": "linked",
        "repo": body.repo,
        "github_repo": body.github_repo,
    }))).into_response()
}

/// Uninstall a repository (same engine as `ohub uninstall`). Protected.
pub async fn uninstall_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<AppAction>,
) -> impl IntoResponse {
    let args = crate::cli::UninstallArgs {
        repo: body.repo,
        purge: body.purge,
        yes: true,
        force: body.force,
        interactive: body.interactive,
    };
    let result = {
        let mut cm = app_state.config_manager.lock().await;
        let mut sm = app_state.state_manager.lock().await;
        crate::commands::uninstall::execute(args, &mut cm, &mut sm).await
    };
    action_result(result)
}

/// Update a repository (same engine as `ohub update <repo>`). Protected.
/// Starts the download in the background and returns a job ID immediately.
/// The frontend polls `GET /apps/update-progress?job_id=...` for progress.
pub async fn update_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<AppAction>,
) -> impl IntoResponse {
    let repo = body.repo;
    let asset_name = body.asset.clone();
    let arch = parse_arch(body.arch.as_deref());

    let (token, download_dir, install_dir) = {
        let cm = app_state.config_manager.lock().await;
        let c = cm.get();
        (cm.github_token(), c.download_dir.clone(), c.install_dir.clone())
    };

    // Require the repo to already be a GitHub repo (owner/repo).
    // Folder-added apps are linked via /apps/link-repo before updating.
    if !repo.contains('/') {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("{repo} is a folder-added app — link it to a GitHub repo first via /apps/link-repo")
            })),
        )
            .into_response();
    }

    // Fetch release info to determine the asset and download URL
    let cm_guard = app_state.config_manager.lock().await;
    let _rc = crate::utils::retry::RetryConfig::from_config(&cm_guard);
    let token_clone = cm_guard.github_token();
    drop(cm_guard);

    let registry = crate::core::registries::Registry::GitHub(
        crate::core::registries::GitHubRegistry::new(),
    );
    let registry_release = match crate::core::registries::Registry::fetch_latest_release(&registry, &repo, token_clone.as_deref()).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({"error": format!("Failed to fetch release for {repo}: {e}")})),
            ).into_response();
        }
    };

    // Convert RegistryRelease -> install::GitHubRelease
    let release = crate::commands::install::GitHubRelease {
        tag_name: registry_release.tag_name.clone(),
        name: registry_release.name.clone(),
        prerelease: registry_release.prerelease,
        draft: registry_release.draft,
        assets: registry_release.assets.into_iter().map(|a| crate::commands::install::GitHubAsset {
            name: a.name,
            browser_download_url: a.browser_download_url,
            size: a.size,
            content_type: a.content_type,
        }).collect(),
        zipball_url: registry_release.zipball_url,
        tarball_url: registry_release.tarball_url,
    };

    // Select asset
    let asset = if let Some(name) = &asset_name {
        release
            .assets
            .iter()
            .find(|a| a.name == *name)
            .cloned()
    } else {
        match crate::commands::install::select_asset(&release, &arch, None, true) {
            Ok(a) => Some(a),
            Err(_) => None,
        }
    };

    let asset = match asset {
        Some(a) => a,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "No installable asset found in release"})),
            )
                .into_response();
        }
    };

    let download_url = asset.browser_download_url.clone();
    let download_path = download_dir.join(&asset.name);
    let release_tag_name = release.tag_name.clone();
    std::fs::create_dir_all(&download_dir).ok();
    // Remove any stale .part file from a previously interrupted download so
    // we don't append to it and corrupt the new download.
    let _ = std::fs::remove_file(download_path.with_extension("part"));

    let job_id = Uuid::new_v4().to_string();
    let downloads = app_state.downloads.clone();

    let token_for_spawn = token.clone();
    let job_id_clone = job_id.clone();
    let repo_clone = repo.clone();
    let asset_clone = asset.clone();
    let asset_name_for_response = asset.name.clone();
    let release_tag_name_clone = release_tag_name.clone();

    // Create the download job in the registry so the frontend can poll progress
    {
        let mut map = downloads.lock().unwrap();
        map.insert(job_id.clone(), crate::webui::downloads::DownloadJob {
            id: job_id.clone(),
            url: download_url.clone(),
            label: asset.name.clone(),
            dest: download_path.display().to_string(),
            total: 0,
            downloaded: 0,
            status: "starting".to_string(),
            speed: None,
            eta: None,
            error: None,
            cancel: Arc::new(AtomicBool::new(false)),
            token: token_for_spawn.clone(),
        });
    }

    let downloads_clone = downloads.clone();
    let state_manager = app_state.state_manager.clone();
    let config_manager = app_state.config_manager.clone();
    let install_dir_clone = install_dir.clone();
    let download_dir_clone = download_dir.clone();

    tokio::spawn(async move {
        // --- Download phase ---
        {
            let mut map = downloads_clone.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id_clone) {
                job.status = "downloading".to_string();
            }
        }

        // Run the chunked download (updates the registry with progress).
        // Each chunk request has a 30s timeout; retries use exponential backoff.
        // Pass the known asset size to avoid probing.
        let cancel = {
            let map = downloads_clone.lock().unwrap();
            map.get(&job_id_clone).map(|j| j.cancel.clone()).unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
        };
        crate::webui::downloads::run_download_with_size(
            downloads_clone.clone(),
            job_id_clone.clone(),
            download_url.clone(),
            download_path.clone(),
            token_for_spawn.clone(),
            cancel,
            None,
            Some(config_manager.lock().await.get().timeout_seconds),
            // overall timeout from config — slow connections can still be cancelled via Cancel button
            Some(asset.size), // known asset size from GitHub API
            0, // resume_from: start from beginning
        );

        // Check if download succeeded before proceeding to install.
        let download_ok = {
            let map = downloads_clone.lock().unwrap();
            map.get(&job_id_clone).map(|j| j.status == "completed").unwrap_or(false)
        };
        if !download_ok {
            // Download failed; error already recorded in job status.
            return;
        }

        // Verify downloaded file size matches expected asset size (catches incomplete downloads)
        let expected_size = asset.size;
        let asset_name = asset.name.clone();
        if expected_size > 0 {
            let actual_size = std::fs::metadata(&download_path).map(|m| m.len()).unwrap_or(0);
            if actual_size != expected_size {
                let err_msg = format!(
                    "Download failed: {} wrote {} bytes, expected {}",
                    asset_name, actual_size, expected_size
                );
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                let mut map = downloads_clone.lock().unwrap();
                if let Some(job) = map.get_mut(&job_id_clone) {
                    job.error = Some(err_msg);
                }
                return;
            }
        }

        // Verify checksum if enabled — fail closed when no digest is available,
        // matching the CLI's behavior in `ohub install`.
        let cm_guard_checksum = app_state.config_manager.lock().await;
        let should_verify = cm_guard_checksum.get().verify_checksums;
        drop(cm_guard_checksum);

        if should_verify {
            let release_for_checksum = crate::commands::install::GitHubRelease {
                tag_name: release_tag_name.clone(),
                name: release.name.clone(),
                prerelease: release.prerelease,
                draft: release.draft,
                assets: release.assets.iter().map(|a| crate::commands::install::GitHubAsset {
                    name: a.name.clone(),
                    browser_download_url: a.browser_download_url.clone(),
                    size: a.size,
                    content_type: a.content_type.clone(),
                }).collect(),
                zipball_url: release.zipball_url.clone(),
                tarball_url: release.tarball_url.clone(),
            };
            let expected_hash = match fetch_published_checksum(&release_for_checksum, &asset_name, token_for_spawn.as_deref()).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    let err_msg = format!(
                        "Checksum verification enabled but no checksum available for {}",
                        asset_name
                    );
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
                Err(e) => {
                    let err_msg = format!("Failed to fetch checksum: {e}");
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
            };
            let actual_bytes = match std::fs::read(&download_path) {
                Ok(b) => b,
                Err(e) => {
                    let err_msg = format!("Failed to read downloaded file: {e}");
                    update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                    let mut map = downloads_clone.lock().unwrap();
                    if let Some(job) = map.get_mut(&job_id_clone) {
                        job.error = Some(err_msg);
                    }
                    return;
                }
            };
            let actual_hash = crate::core::assets::calculate_sha256_bytes(&actual_bytes);
            if !expected_hash.eq_ignore_ascii_case(&actual_hash) {
                let err_msg = format!("Checksum mismatch for {asset_name}");
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(err_msg.clone()));
                let mut map = downloads_clone.lock().unwrap();
                if let Some(job) = map.get_mut(&job_id_clone) {
                    job.error = Some(err_msg);
                }
                return;
            }
        }

        // --- Install phase ---
        {
            let mut map = downloads_clone.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id_clone) {
                job.status = "installing".to_string();
            }
        }

        let sm = state_manager.lock().await;
        let is_folder_app = sm.get_installed(&repo_clone)
            .map(|e| {
                // Explicit flag takes precedence; fall back to install_path
                // being a file for backwards compatibility with old state.
                e.is_folder_app
                    || PathBuf::from(&e.install_path).is_file()
            })
            .unwrap_or(false);
        drop(sm);

        let result = if is_folder_app {
            let mut sm = state_manager.lock().await;
            // Derive the real install directory from the existing entry's
            // install_path (folder apps update in place), not config.install_dir/repo.
            let real_install_dir = sm.get_installed(&repo_clone)
                .map(|e| {
                    let entry_path = PathBuf::from(&e.install_path);
                    if entry_path.is_file() {
                        entry_path.parent().unwrap_or(&entry_path).to_path_buf()
                    } else if entry_path.is_dir() {
                        entry_path
                    } else {
                        install_dir_clone.join(&repo_clone)
                    }
                })
                .unwrap_or_else(|| install_dir_clone.join(&repo_clone));
            crate::commands::update::install_folder_app(
                &repo_clone,
                &crate::core::normalize_version(&release_tag_name_clone),
                &download_path,
                &real_install_dir,
                &mut sm,
                None,
                true, // quiet
            ).await
        } else {
            let mut sm = state_manager.lock().await;
            let cm_guard = config_manager.lock().await;
            let _rc = crate::utils::retry::RetryConfig::from_config(&cm_guard);
            drop(cm_guard);
            crate::commands::update::install_release(
                &repo_clone,
                &crate::core::normalize_version(&release_tag_name_clone),
                &release,
                token_for_spawn.as_deref(),
                &*config_manager.lock().await,
                &mut sm,
                Some(asset_clone),
                true, // quiet
                None, // previous_version
                &arch,
            ).await
        };

        match result {
            Ok(()) => {
                update_job_status(&downloads_clone, &job_id_clone, "completed", None);
                // Purge old duplicate download assets so the download folder
                // doesn't grow unboundedly across repeated updates.
                let _ = crate::commands::update::cleanup_download_folder(&download_dir_clone);
            }
            Err(e) => {
                update_job_status(&downloads_clone, &job_id_clone, "error", Some(format!("{e:#}")));
            }
        }
    });

    (StatusCode::ACCEPTED, Json(serde_json::json!({
        "job_id": job_id,
        "status": "started",
        "repo": repo,
        "asset": asset_name_for_response,
    }))).into_response()
}

/// Helper to update a download job's status.
fn update_job_status(
    registry: &crate::webui::downloads::DownloadRegistry,
    job_id: &str,
    status: &str,
    error: Option<String>,
) {
    if let Ok(mut map) = registry.lock() {
        if let Some(job) = map.get_mut(job_id) {
            job.status = status.to_string();
            job.error = error;
        }
    }
}

/// Progress for an in-progress update job.
#[derive(Serialize)]
pub struct UpdateProgress {
    pub job_id: String,
    pub status: String,
    pub downloaded: u64,
    pub total: u64,
    pub speed: Option<u64>,
    pub eta: Option<u64>,
    pub error: Option<String>,
    pub label: String,
}

/// Query: ?job_id=...
pub async fn update_progress(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let job_id = match params.get("job_id") {
        Some(id) => id.clone(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "job_id query parameter required"})),
            ).into_response();
        }
    };

    let map = app_state.downloads.lock().unwrap();
    match map.get(&job_id) {
        Some(job) => {
            let progress = UpdateProgress {
                job_id: job.id.clone(),
                status: job.status.clone(),
                downloaded: job.downloaded,
                total: job.total,
                speed: job.speed,
                eta: job.eta,
                error: job.error.clone(),
                label: job.label.clone(),
            };
            (StatusCode::OK, Json(progress)).into_response()
        }
        None => {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "job_id": job_id,
                    "status": "not_found",
                    "downloaded": 0u64,
                    "total": 0u64,
                    "speed": Option::<u64>::None,
                    "eta": Option::<u64>::None,
                    "error": Some("Job not found in registry".to_string()),
                    "label": ""
                })),
            ).into_response()
        }
    }
}

/// Check one repository for updates (same engine as `ohub check <repo>`).
/// When `repo` is empty, checks all managed apps. Protected.
pub async fn check_app(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<AppAction>,
) -> impl IntoResponse {
    let repo = if body.repo.is_empty() { None } else { Some(body.repo.clone()) };
    let args = crate::cli::CheckArgs {
        repo,
        outdated_only: false,
        prerelease: body.prerelease,
        yes: true,
        all: body.candidates,
        candidates: body.candidates,
        reset: body.reset,
        arch: parse_arch(body.arch.as_deref()),
        timeout: None,
        notes: false,
        force: false,
        dry_run: false,
        quiet: true,
        log: None,
    };
    let result = {
        let cm = app_state.config_manager.lock().await;
        let mut sm = app_state.state_manager.lock().await;
        crate::commands::check::execute(args, &cm, &mut sm, crate::cli::OutputFormat::Table).await
    };
    action_result(result)
}

// ---------- Login (Windows admin credentials) ----------

#[derive(Deserialize)]
pub struct LoginBody {
    pub username: Option<String>,
    pub password: Option<String>,
    /// Sign in as the Windows account running the ohub process (must be admin).
    pub use_current_user: Option<bool>,
}

/// Insert a session token and return it.
async fn issue_session(app_state: &std::sync::Arc<crate::webui::AppState>) -> String {
    let token = uuid::Uuid::new_v4().to_string();
    app_state.sessions.lock().await.insert(token.clone());
    token
}

/// Result of running a PowerShell sign-in script.
enum PsResult {
    Ok(String),      // script succeeded, stdout is the user name
    Rejected,        // shell ran but script exited non-zero (bad creds / not admin)
    NotFound,        // neither powershell nor pwsh exists on this machine
}

/// Run an encoded PowerShell sign-in script.
/// Tries the full path to powershell.exe (from `find_powershell`) then `pwsh`.
fn run_ps(script: &str) -> PsResult {
    let encoded = base64_utf16le(script);
    for shell in [crate::commands::self_update::find_powershell(), "pwsh".to_string()] {
        match std::process::Command::new(&shell)
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
            .output()
        {
            Ok(out) if out.status.success() => {
                return PsResult::Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            }
            Ok(_) => return PsResult::Rejected,   // shell exists, script rejected
            Err(_) => continue,                    // shell not found, try next
        }
    }
    PsResult::NotFound
}

/// Sign in with a Windows admin account on this machine.
///
/// Public route (it IS the login). Two modes:
/// - `{username, password}`: validated against the local SAM via PowerShell
///   `PrincipalContext.ValidateCredentials` (encoded command, password never
///   in a process list).
/// - `{use_current_user: true}`: no password needed; the account running the
///   ohub process must be a local administrator.
///
/// Both issue a session token accepted by the auth middleware.
/// Windows only; elsewhere returns 501.
pub async fn login(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
    Json(body): Json<LoginBody>,
) -> impl IntoResponse {
    if !cfg!(windows) {
        return (StatusCode::NOT_IMPLEMENTED, Json(serde_json::json!({
            "error": "Windows admin sign-in is available on Windows only. Use a Bearer token instead."
        }))).into_response();
    }
    let verified_user = if body.use_current_user == Some(true) {
        let script = "$wi = [System.Security.Principal.WindowsIdentity]::GetCurrent(); $wp = New-Object System.Security.Principal.WindowsPrincipal($wi); if ($wp.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)) { $wi.Name; exit 0 } else { exit 1 }";
        match run_ps(script) {
            PsResult::Ok(name) => Some(name),
            PsResult::Rejected => return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "Current process is not running as administrator. Right-click ohub and run as administrator, or sign in with a Windows admin username/password below."}))).into_response(),
            PsResult::NotFound => return (StatusCode::NOT_IMPLEMENTED, Json(serde_json::json!({"error": "PowerShell is not available on this machine. Use a GitHub token instead (Sign in → Use GitHub token)."}))).into_response(),
        }
    } else {
        let username = body.username.unwrap_or_default();
        let password = body.password.unwrap_or_default();
        if username.is_empty() || password.is_empty() {
            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({
                "error": "Provide username+password or use_current_user"
            }))).into_response();
        }
        // Pass credentials via environment variables, not inline interpolation,
        // to avoid shell metacharacter injection and keep the password out of
        // the script string (it is base64-encoded as -EncodedCommand).
        let script = "$u = $env:OHUB_LOGIN_USER; $p = $env:OHUB_LOGIN_PASS; $ctx = New-Object System.DirectoryServices.AccountManagement.PrincipalContext([System.DirectoryServices.AccountManagement.ContextType]::Machine); if ($ctx.ValidateCredentials($u, $p)) { $env:USERNAME; exit 0 } else { exit 1 }";
        std::env::set_var("OHUB_LOGIN_USER", &username);
        std::env::set_var("OHUB_LOGIN_PASS", &password);
        match run_ps(script) {
            PsResult::Ok(_) => Some(username),
            PsResult::Rejected => return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "Invalid Windows username or password"}))).into_response(),
            PsResult::NotFound => return (StatusCode::NOT_IMPLEMENTED, Json(serde_json::json!({"error": "PowerShell is not available on this machine. Use a GitHub token instead (Sign in → Use GitHub token)."}))).into_response(),
        }
    };
    match verified_user {
        Some(user) => {
            let token = issue_session(&app_state).await;
            (StatusCode::OK, Json(serde_json::json!({"token": token, "user": user}))).into_response()
        }
        None => (StatusCode::UNAUTHORIZED, Json(serde_json::json!({
            "error": "Invalid Windows credentials or current user is not an administrator"
        }))).into_response(),
    }
}

// ---------- Doctor ----------

/// Diagnose the ObtainHub environment and configuration. Public.
pub async fn doctor(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let config = app_state.config_manager.lock().await;
    let cfg = config.get();
    let info = serde_json::json!({
        "version": crate::core::current_version(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "install_dir": cfg.install_dir.display().to_string(),
        "download_dir": cfg.download_dir.display().to_string(),
        "shim_dir": cfg.shim_dir.display().to_string(),
        "github_token_configured": config.github_token().is_some(),
        "token_source": config.token_source().to_string(),
        "schedule_enabled": cfg.schedule.enabled,
        "schedule_interval_hours": cfg.schedule.interval_hours,
        "parallel_downloads": cfg.parallel_downloads,
        "timeout_seconds": cfg.timeout_seconds,
        "verify_checksums": cfg.verify_checksums,
        "auto_cleanup": cfg.auto_cleanup,
    });
    Json(info)
}

// ---------- Directory Usage ----------

/// Get disk usage information for configured directories. Public.
pub async fn directory_usage(
    State(app_state): State<std::sync::Arc<crate::webui::AppState>>,
) -> impl IntoResponse {
    let config_manager = app_state.config_manager.lock().await;
    let cfg = config_manager.get();

    let get_usage = |path: &std::path::Path| -> serde_json::Value {
        match path.metadata() {
            Ok(_meta) => {
                let (total, free) = get_disk_space(path);
                serde_json::json!({
                    "path": path.display().to_string(),
                    "exists": true,
                    "total_bytes": total,
                    "free_bytes": free,
                    "used_bytes": total.saturating_sub(free),
                    "total_formatted": format_bytes(total),
                    "free_formatted": format_bytes(free),
                    "used_formatted": format_bytes(total.saturating_sub(free)),
                })
            }
            Err(_) => {
                serde_json::json!({
                    "path": path.display().to_string(),
                    "exists": false,
                    "total_bytes": 0,
                    "free_bytes": 0,
                    "used_bytes": 0,
                    "total_formatted": "0 B",
                    "free_formatted": "0 B",
                    "used_formatted": "0 B",
                })
            }
        }
    };

    let info = serde_json::json!({
        "install_dir": get_usage(&cfg.install_dir),
        "download_dir": get_usage(&cfg.download_dir),
        "shim_dir": get_usage(&cfg.shim_dir),
    });

    Json(info)
}

/// Get total and free disk space for a path (Windows).
#[cfg(windows)]
fn get_disk_space(path: &std::path::Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    let mut free_bytes: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free_bytes: u64 = 0;

    unsafe {
        if windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes,
            &mut total_bytes,
            &mut total_free_bytes,
        ) != 0 {
            return (total_bytes, total_free_bytes);
        }
    }

    (0, 0)
}

/// Get total and free disk space for a path (Unix).
#[cfg(unix)]
fn get_disk_space(path: &std::path::Path) -> (u64, u64) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = match CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return (0, 0),
    };

    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path_c.as_ptr(), &mut stat) == 0 {
            let total = stat.f_blocks * stat.f_frsize;
            let free = stat.f_bavail * stat.f_frsize;
            return (total, free);
        }
    }

    (0, 0)
}

/// Format bytes into human-readable string.
fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit_idx = 0;

    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }

    format!("{:.1} {}", size, UNITS[unit_idx])
}

// ---------- Version ----------

/// Return the ObtainHub CLI version. Public.
/// Uses git describe (tag) if available, falls back to Cargo.toml version.
/// This ensures WebUI, CLI, and installer versions all match the release tag.
pub async fn version() -> impl IntoResponse {
    let version = crate::core::current_version();
    Json(serde_json::json!({
        "version": version,
    }))
}

// ---------- Help ----------

/// Full `ohub --help` text plus WebUI feature explanations. Public.
pub async fn help_text() -> impl IntoResponse {
    use clap::CommandFactory;
    let cli_help = crate::cli::Cli::command().render_long_help().to_string();
    let webui_help = r#"

================================================================================
ObtainHub WebUI — feature guide
================================================================================

Pages:
  Dashboard   — Overview: app count, stats, recent activity.
  Apps        — List/manage installed apps; search GitHub and install new ones.
               • Installed tab — Check/Update/Uninstall/Remove per app.
               • Find & Install — Search GitHub repos, see last release time,
                 install status badge (Installed / –), Install or Manage button.
               • Sources — Manage package sources (URLs to search).
  Config      — All config values editable (Install Dir, Proxy, Timeouts,
                Schedule, etc.). Click Save Changes to PUT /config.
                GitHub token section — add/remove token for authenticated
                GitHub API access (higher rate limits, private repos).
                Read-only info: Groups, Token Source.
  Downloads   — Active and completed downloads with progress bars, speed, ETA.
  Help        — This page.
  Doctor      — System diagnosis (powershell, pwsh, network, paths).
  State Export— Download full state.json backup.
  Logs        — Server-side log tail.

Buttons that require authentication (when --auth or GitHub token set):
  Check, Update, Uninstall, Remove — require a GitHub token.
  Install from search — no token required.

Loading / concurrency protection:
  A global loading overlay appears while any request is in flight.
  All action buttons are disabled during a request to prevent duplicate
  concurrent submissions.

Single instance:
  Running "ohub webui" a second time detects the running instance,
  reports its PID, and opens the existing WebUI in the browser instead
  of starting a duplicate server.

CLI commands available in WebUI:
  ohub search, ohub list, ohub check, ohub update, ohub install,
  ohub uninstall, ohub remove, ohub add, ohub config, ohub doctor,
  ohub self-update, ohub rollback, ohub source, ohub shim, ohub state.

Add to management types:
  github  — GitHub repository (owner/repo)
  zip     — Direct ZIP URL download
  folder  — Local folder (creates a shim wrapper)
"#;
    let full = format!("{}\n{}", cli_help, webui_help);
    ([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], full)
}

/// Cleanup request body for WebUI.
#[derive(Deserialize)]
pub struct CleanupRequest {
    pub action: String,
    pub force: bool,
}

/// Run cleanup operations via WebUI. Mirrors `ohub cleanup` CLI.
pub async fn cleanup(
    State(app_state): State<Arc<crate::webui::AppState>>,
    Json(body): Json<CleanupRequest>,
) -> impl IntoResponse {
    let config_manager = app_state.config_manager.lock().await;
    let config = config_manager.get();
    let download_dir = config.download_dir.clone();
    let install_dir = config.install_dir.clone();
    drop(config_manager);

    let action = body.action.as_str();
    let force = body.force;
    let mut cleaned_count = 0u64;
    let mut messages: Vec<String> = Vec::new();

    let run_downloads = action == "downloads" || action == "all";
    let run_repos = action == "repos" || action == "all";

    // Clean old versioned archives in download folder, keeping newest per app.
    if run_downloads && download_dir.exists() {
        let mut groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&download_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let base = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                groups.entry(base).or_default().push(path);
            }
        }
        for (_, mut files) in groups {
            if files.len() <= 1 {
                continue;
            }
            files.sort_by(|a, b| {
                let ma = a.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                let mb = b.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                mb.cmp(&ma)
            });
            for path in files.into_iter().skip(1) {
                if force {
                    match std::fs::remove_file(&path) {
                        Ok(_) => {
                        cleaned_count += 1;
                        messages.push(format!("Removed old archive: {}", path.display()));
                        }
                        Err(e) => messages.push(format!("Failed to remove {}: {}", path.display(), e)),
                    }
                } else {
                    messages.push(format!("[DRY RUN] Would remove old archive: {}", path.display()));
                }
            }
        }
    }

    // Clean empty repo folders under install_dir/repos (or install_dir itself).
    if run_repos && install_dir.exists() {
        let mut empty_dirs: Vec<PathBuf> = Vec::new();
        for entry in WalkDir::new(&install_dir)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if path.is_dir() && path != install_dir {
                if let Ok(rd) = std::fs::read_dir(path) {
                    if rd.count() == 0 {
                        empty_dirs.push(path.to_path_buf());
                    }
                }
            }
        }
        // Remove deepest first
        empty_dirs.sort_by_key(|b| std::cmp::Reverse(b.components().count()));
        for dir in empty_dirs {
            if force {
                match std::fs::remove_dir(&dir) {
                    Ok(_) => {
                        cleaned_count += 1;
                        messages.push(format!("Removed empty folder: {}", dir.display()));
                    }
                    Err(e) => messages.push(format!("Failed to remove {}: {}", dir.display(), e)),
                }
            } else {
                messages.push(format!("[DRY RUN] Would remove empty folder: {}", dir.display()));
            }
        }
    }

    let dry_run_label = if force { "" } else { " (dry run)" };
    let summary = format!(
        "Cleanup{dry_run_label}: {} item(s) cleaned{}",
        cleaned_count,
        if cleaned_count > 0 { "" } else { ", nothing to clean" }
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "action": action,
            "force": force,
            "cleaned_count": cleaned_count,
            "summary": summary,
            "messages": messages,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn purge_repo_downloads_matches_prefix_not_substring() {
        let dir = tempfile::tempdir().unwrap();

        // Files that should be purged for repo "owner/repo"
        fs::write(dir.path().join("owner_repo-1.0.0.exe"), b"data").unwrap();
        fs::write(dir.path().join("repo-setup.msi"), b"data").unwrap();

        // Files that should NOT be purged (substring match only)
        fs::write(dir.path().join("my-repo-tool.exe"), b"data").unwrap();
        fs::write(dir.path().join("otherapp-2.0.zip"), b"data").unwrap();

        purge_repo_downloads(dir.path(), "owner/repo");

        assert!(!dir.path().join("owner_repo-1.0.0.exe").exists(), "slug-prefixed file should be purged");
        assert!(!dir.path().join("repo-setup.msi").exists(), "short-name-prefixed file should be purged");
        assert!(dir.path().join("my-repo-tool.exe").exists(), "substring-only match should NOT be purged");
        assert!(dir.path().join("otherapp-2.0.zip").exists(), "unrelated file should NOT be purged");
    }

    #[test]
    fn purge_repo_downloads_ignores_missing_dir() {
        let path = std::path::Path::new("/tmp/obtainhub-nonexistent-download-dir-12345");
        // Should not panic or error
        purge_repo_downloads(path, "owner/repo");
    }

    #[test]
    fn purge_repo_downloads_handles_single_segment_repo() {
        let dir = tempfile::tempdir().unwrap();

        fs::write(dir.path().join("myapp-1.0.exe"), b"data").unwrap();
        fs::write(dir.path().join("myapp-tools.zip"), b"data").unwrap();

        purge_repo_downloads(dir.path(), "myapp");

        assert!(!dir.path().join("myapp-1.0.exe").exists(), "exact short-name match should be purged");
        assert!(!dir.path().join("myapp-tools.zip").exists(), "short-name prefix match should be purged");
    }
}