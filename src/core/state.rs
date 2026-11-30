use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use dirs;

/// Strip a leading `v`/`V` so `v3.9` and `3.9` compare equal.
pub fn normalize_version(v: &str) -> String {
    let v = v.trim();
    let v = v.strip_prefix('v').or_else(|| v.strip_prefix('V')).unwrap_or(v);
    v.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct State {
    pub installed: HashMap<String, InstalledRepo>,
    pub last_update_check: Option<chrono::DateTime<chrono::Utc>>,
    pub metadata: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstalledRepo {
    pub repo: String,
    pub version: String,
    pub install_path: PathBuf,
    pub installed_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub checksum: Option<String>,
    pub metadata: serde_json::Value,
    /// Previous version for rollback support
    pub previous_version: Option<String>,
    /// Previous install path for rollback support
    pub previous_install_path: Option<PathBuf>,
    /// Dependencies on other managed repositories (owner/repo format)
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Whether this repo is a dependency of another repo (prevents auto-removal)
    #[serde(default)]
    pub is_dependency: bool,
    /// Uninstaller command the app's own installer registered in the Windows
    /// uninstall registry. Used by `ohub uninstall` to actually remove the app.
    #[serde(default)]
    pub uninstaller: Option<String>,
    /// Whether a newer version is available (set by `ohub check`)
    #[serde(default)]
    pub update_available: bool,
    /// Latest version from GitHub releases (set by `ohub check`)
    #[serde(default)]
    pub latest_version: Option<String>,
    /// True when this app was added as a local folder (zip/portable extracts in place).
    /// Without this flag, updates would treat zip/portable apps as installer-mode
    /// and never extract the archive.
    #[serde(default)]
    pub is_folder_app: bool,
}

pub struct StateManager {
    state: State,
    state_path: PathBuf,
}

impl StateManager {
    pub fn new() -> Result<Self> {
        let state_dir = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ObtainHub");
        
        std::fs::create_dir_all(&state_dir)?;
        
        let state_path = state_dir.join("state.json");
        
        let state = if state_path.exists() {
            let content = std::fs::read_to_string(&state_path)?;
            serde_json::from_str(&content)?
        } else {
            State::default()
        };
        
        Ok(Self { state, state_path })
    }
    
    pub fn get(&self) -> &State {
        &self.state
    }
    
    pub fn get_mut(&mut self) -> &mut State {
        &mut self.state
    }
    
    pub fn save(&self) -> Result<()> {
        self.save_at(&self.state_path)
    }

    /// Write the state to an arbitrary path.
    ///
    /// The restore command uses it to put a restored state somewhere other
    /// than the live one.
    pub fn save_at(&self, path: &Path) -> Result<()> {
        let content = serde_json::to_string_pretty(&self.state)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Atomic write
        let tmp_path = path.with_extension("tmp");
        std::fs::write(&tmp_path, content)?;
        std::fs::rename(tmp_path, path)?;
        Ok(())
    }
    
    pub fn add_installed(&mut self, repo: InstalledRepo) {
        self.state.installed.insert(repo.repo.clone(), repo);
    }
    
    pub fn remove_installed(&mut self, repo: &str) -> Option<InstalledRepo> {
        self.state.installed.remove(repo)
    }
    
    pub fn get_installed(&self, repo: &str) -> Option<&InstalledRepo> {
        self.state.installed.get(repo)
    }
    
    pub fn list_installed(&self) -> Vec<&InstalledRepo> {
        self.state.installed.values().collect()
    }

    /// Re-read state.json from disk, discarding the in-memory cache.
    /// This keeps the WebUI in sync with changes made by the CLI (install,
    /// uninstall, update) between HTTP requests.
    pub fn reload(&mut self) -> Result<()> {
        if self.state_path.exists() {
            let content = std::fs::read_to_string(&self.state_path)?;
            self.state = serde_json::from_str(&content)?;
        } else {
            self.state = State::default();
        }
        Ok(())
    }
    
    pub fn path(&self) -> &PathBuf {
        &self.state_path
    }
    
    pub fn get_all_apps(&self) -> Vec<&InstalledRepo> {
        self.state.installed.values().collect()
    }

    pub fn clear(&mut self) -> Result<()> {
        self.state.installed.clear();
        self.state.last_update_check = None;
        self.state.metadata.clear();
        self.save()
    }

    pub fn repair(&mut self) -> Result<()> {
        // Ensure state directory exists
        if let Some(parent) = self.state_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Save to repair any corruption
        self.save()
    }
}