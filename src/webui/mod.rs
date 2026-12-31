use axum::{routing::get, Router, middleware};
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::fs;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use anyhow::Context;

mod routes;
mod downloads;
mod auth;


/// Shared state for the WebUI server.
///
/// `ConfigManager` and `StateManager` are wrapped in `tokio::sync::Mutex` so
/// that all HTTP handlers see the same in-memory state. Mutating through a
/// clone (which the previous code did) wrote to disk but left the original
/// `Arc` stale, so `GET /apps` and `GET /config` never reflected writes.
pub struct AppState {
    pub config_manager: Arc<Mutex<crate::core::config::ConfigManager>>,
    pub state_manager: Arc<Mutex<crate::core::state::StateManager>>,
    /// Require Bearer token auth on protected endpoints when true.
    pub auth_enabled: bool,
    /// Live download jobs, shared with the download handlers.
    pub downloads: downloads::DownloadRegistry,
    /// Session tokens issued by POST /auth/login (Windows admin sign-in).
    pub sessions: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
}

/// Embedded static file content (compiled into the binary).
const INDEX_HTML: &str = include_str!("static/index.html");
const STYLE_CSS: &str = include_str!("static/style.css");
const APP_JS: &str = include_str!("static/app.js");

/// HTML dashboard handler for `GET /`. Always public (no auth required).
/// Serves the professional static index.html embedded in the binary.
/// `no-cache` so browsers always pick up the embedded assets after an update.
async fn spa() -> ([(axum::http::header::HeaderName, &'static str); 2], &'static str) {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX_HTML,
    )
}

/// Serve embedded static file at `/static/<path>`.
/// Content-Type matters: `<script type="module">` is rejected by browsers
/// unless the MIME type is JavaScript, and CSS should be text/css.
async fn static_file_embedded(
    axum::extract::Path(path): axum::extract::Path<String>,
) -> Result<([(axum::http::header::HeaderName, &'static str); 2], &'static str), axum::http::StatusCode> {
    if path.contains("..") {
        return Err(axum::http::StatusCode::NOT_FOUND);
    }
    let (content, content_type) = match path.as_str() {
        "style.css" => (STYLE_CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        _ => return Err(axum::http::StatusCode::NOT_FOUND),
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        content,
    ))
}

/// Path to the WebUI PID file, used by `ohub self-update` to stop the server
/// before replacing the binary.
fn webui_pid_file() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ObtainHub")
        .join("webui.pid")
}

/// Write the current process ID to the PID file.
fn write_pid_file() -> anyhow::Result<()> {
    if let Some(parent) = webui_pid_file().parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(webui_pid_file(), std::process::id().to_string())?;
    Ok(())
}

/// Remove the PID file on shutdown, but only if it still names this process —
/// a newer WebUI instance may have overwritten it.
fn remove_pid_file() {
    let pid_file = webui_pid_file();
    if let Ok(content) = fs::read_to_string(&pid_file) {
        if content.trim() == std::process::id().to_string() {
            let _ = fs::remove_file(&pid_file);
        }
    }
}

/// Start the WebUI HTTP server.
///
/// Runs an axum server on the given address. The server shares config/state
/// files with the CLI via the existing `ConfigManager` and `StateManager`.
///
/// The `/` route is always public. `GET /apps` is public. API routes that
/// modify state (`PUT /config`, `POST/DELETE /config/github-token`,
/// `POST/DELETE /apps`, `POST/DELETE /config/sources`, `/downloads/*`,
/// `/update-check`) require Bearer token auth when `auth_enabled` is true
/// (`--auth` flag).
pub async fn run_webui(
    addr: SocketAddr,
    config_manager: crate::core::config::ConfigManager,
    state_manager: crate::core::state::StateManager,
    auth_enabled: bool,
) -> anyhow::Result<SocketAddr> {
    let app_state = Arc::new(AppState {
        config_manager: Arc::new(Mutex::new(config_manager)),
        state_manager: Arc::new(Mutex::new(state_manager)),
        auth_enabled,
        downloads: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        sessions: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
    });

    // Write PID file so `ohub self-update` can stop the WebUI before updating.
    if let Err(e) = write_pid_file() {
        warn!("Failed to write WebUI PID file: {e}");
    }

    let downloads_log = app_state.downloads.clone();
    let app = Router::new()
        // Public read-only routes
        .route("/", get(spa))
        .route("/static/*path", get(static_file_embedded))
        .route("/apps", get(routes::list_apps))
        .route("/apps/assets", get(routes::list_assets))
        .route("/config", get(routes::get_config))
        .route("/config/sources", get(routes::list_sources))
        // Token setup is public only until a token exists (see auth.rs bootstrap)
        .route("/config/github-token", axum::routing::post(routes::post_github_token))
        // Protected write routes (auth middleware applied below)
        .route("/config", axum::routing::put(routes::put_config))
        .route("/config/browse-folder", axum::routing::post(routes::browse_folder))
        .route("/config/open-folder", axum::routing::post(routes::open_folder))
        .route("/config/github-token", axum::routing::delete(routes::delete_github_token))
        .route("/apps/link-repo", axum::routing::post(routes::link_repo))
        .route("/apps", axum::routing::post(routes::post_app))
        .route("/apps/scan-folder", axum::routing::post(routes::scan_folder))
        .route("/apps/candidates", axum::routing::post(routes::candidates))
        .route("/apps/*repo", axum::routing::delete(routes::delete_app))
        // App actions (same engines as the CLI): repo passed in the JSON body
        // because axum 0.7 wildcards must be the last path segment.
        .route("/apps/install", axum::routing::post(routes::install_app))
        .route("/apps/uninstall", axum::routing::post(routes::uninstall_app))
        .route("/apps/update", axum::routing::post(routes::update_app))
        .route("/apps/update-progress", axum::routing::get(routes::update_progress))
        .route("/apps/check", axum::routing::post(routes::check_app))
        .route("/search", get(routes::search_repos))
        .route("/config/sources", axum::routing::post(routes::post_source))
        .route("/config/sources/*name", axum::routing::delete(routes::delete_source))
        // Protected cleanup routes
        .route("/cleanup", axum::routing::post(routes::cleanup))
        // Protected download routes
        .route("/downloads", axum::routing::get(downloads::list_downloads))
        .route("/downloads", axum::routing::post(downloads::start_download))
        // axum 0.7 path params use `:id` (`{id}` would be a literal segment).
        .route("/downloads/:id/cancel", axum::routing::post(downloads::cancel_download))
        .route("/downloads/:id/pause", axum::routing::post(downloads::pause_download))
        .route("/downloads/:id/resume", axum::routing::post(downloads::resume_download))
        .route("/downloads/:id/remove", axum::routing::post(downloads::remove_download))
        .route("/downloads/:id/open-folder", axum::routing::post(downloads::open_download_folder))
        .route("/downloads/completed", axum::routing::get(downloads::completed_downloads))
        // Protected update check
        .route("/update-check", axum::routing::post(downloads::update_check))
        // Protected diagnostics: full state export and schedule log tail
        .route("/state/export", get(routes::export_state))
        .route("/logs", get(routes::tail_logs))
        .route("/auth/login", axum::routing::post(routes::login))
        .route("/doctor", get(routes::doctor))
        .route("/help", get(routes::help_text))
        .route("/version", get(routes::version))
        .route("/directory-usage", get(routes::directory_usage))
        .with_state(app_state.clone())
        // Apply auth middleware to all routes — public paths are exempted inside the middleware
        .layer(middleware::from_fn_with_state(
            app_state,
            crate::webui::auth::auth_middleware,
        ));

    // Bind the first free port starting at the requested one (up to +9), so a
    // busy default port does not block a new instance — the previous process
    // keeps its port and this one opens the next one.
    let mut listener = None;
    let mut last_err: Option<std::io::Error> = None;
    for offset in 0..10u16 {
        let port = addr.port().saturating_add(offset);
        let try_addr: SocketAddr = format!("{}:{}", addr.ip(), port)
            .parse()
            .context("Failed to parse bind address")?;
        match tokio::net::TcpListener::bind(try_addr).await {
            Ok(l) => {
                if offset > 0 {
                    warn!("Port {} is in use, using {}", addr.port(), port);
                }
                listener = Some(l);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                last_err = Some(e);
            }
            Err(e) => return Err(anyhow::anyhow!("Failed to bind WebUI listener: {e}")),
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => return Err(anyhow::anyhow!(
            "Failed to bind WebUI listener on ports {}-{}: {}",
            addr.port(),
            addr.port().saturating_add(9),
            last_err.map(|e| e.to_string()).unwrap_or_default()
        )),
    };

    let actual_addr = listener.local_addr()?;
    info!("WebUI listening on {actual_addr}");

    // Open the default browser in a background thread (small delay so the
    // server is ready to accept connections), then serve on this task so the
    // process stays alive.
    let open_url = format!("http://{}", actual_addr);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        let opener = if cfg!(windows) { "cmd" } else { "xdg-open" };
        let opener_args: Vec<&str> = if cfg!(windows) {
            vec!["/c", "start", "", &open_url]
        } else {
            vec![&open_url]
        };
        let _ = std::process::Command::new(opener)
            .args(&opener_args)
            .spawn();
    });

    // Background task: log download/install progress to the terminal every 3s
    // so the user running `ohub webui` can see what is happening, with speed and ETA.
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let map = match downloads_log.lock() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let active: Vec<_> = map.values().filter(|j| {
                matches!(j.status.as_str(), "downloading" | "stalled" | "installing")
            }).collect();
            if active.is_empty() {
                continue;
            }
            for job in &active {
                let pct = if job.total > 0 {
                    (job.downloaded as f64 / job.total as f64 * 100.0) as u64
                } else {
                    0
                };
                let speed_str = job.speed.map_or_else(
                    || "—".to_string(),
                    |s| format!("{} B/s", s),
                );
                let eta_str = job.eta.map_or_else(
                    || "—".to_string(),
                    |e| format!("{}s", e),
                );
                let action = match job.status.as_str() {
                    "installing" => "Installing",
                    "stalled" => "Stalled",
                    _ => "Downloading",
                };
                info!(
                    "{} {}: {}/{} bytes ({}%) — {} — ETA {}",
                    action, job.label, job.downloaded, job.total, pct, speed_str, eta_str
                );
            }
        }
    });

    // Serve until Ctrl+C. On the signal the server future is dropped, which
    // closes the listener immediately — graceful drain could wait forever on
    // the browser's keep-alive connection and leave the port open.
    let server = axum::serve(listener, app).into_future();
    tokio::pin!(server);
    tokio::select! {
        res = &mut server => {
            if let Err(e) = res {
                error!("WebUI server error: {e}");
            }
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Ctrl+C received — shutting down WebUI");
        }
    }
    remove_pid_file();
    Ok(actual_addr)
}