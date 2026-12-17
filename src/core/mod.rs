pub mod config;
pub mod rate_limit;
pub mod state;
pub mod logger;
pub mod assets;
pub mod download;
pub mod registries;
pub mod winreg;
pub mod elevate;
pub mod credentials;
pub mod cache;

pub use config::ConfigManager;
pub use state::{normalize_version, StateManager};
pub use winreg::{scan_uninstall_entries, detect_install_change, find_entry_for_repo};
pub use elevate::{run_installer, run_uninstaller};

/// User-Agent sent with every outbound HTTP request.
pub const USER_AGENT: &str = concat!("ObtainHub/", env!("CARGO_PKG_VERSION"));

/// Get the current version string. Uses git describe if available (includes tag),
/// falls back to Cargo.toml version. Ensures CLI, WebUI, and installer versions
/// all match the release tag.
pub fn current_version() -> &'static str {
    option_env!("VERGEN_GIT_DESCRIBE")
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .trim_start_matches('v')
}
