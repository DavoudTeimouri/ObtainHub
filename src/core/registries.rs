use crate::core::ConfigManager;
use crate::cli::Arch;
use anyhow::{Context, Result};
use minreq;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The HTTP timeout for this run, in seconds.
///
/// `ohub <command> --timeout N` sets it; every request reads it from here, so
/// the flag reaches all of them without threading a parameter through every
/// signature. Set once from the config at start-up, overridden by the flag.
static REQUEST_TIMEOUT: AtomicU64 = AtomicU64::new(30);

/// Set the request timeout for this run. The last call wins.
pub fn set_request_timeout(seconds: u64) {
    REQUEST_TIMEOUT.store(seconds, Ordering::Relaxed);
}

/// The request timeout for this run.
pub fn request_timeout() -> Duration {
    Duration::from_secs(REQUEST_TIMEOUT.load(Ordering::Relaxed))
}

/// A GitHub API GET with this run's timeout already applied.
pub fn github_get(url: &str) -> minreq::Request {
    minreq::get(url)
        .with_timeout(request_timeout().as_secs())
        .with_header("User-Agent", crate::core::USER_AGENT)
}

/// HTTP 429 rate limit handling.
const RATE_LIMIT_MAX_RETRIES: u32 = 10;

/// Calculate wait time from rate limit headers.
/// Prefers `Retry-After` (seconds), falls back to `X-RateLimit-Reset` (unix timestamp).
/// Returns None if headers are missing/invalid.
fn rate_limit_wait_seconds(resp: &minreq::Response) -> Option<u64> {
    if let Some(retry_after) = resp.headers.get("retry-after") {
        if let Ok(secs) = retry_after.as_str().trim().parse::<u64>() {
            return Some(secs.clamp(1, 3600));
        }
    }
    if let Some(reset) = resp.headers.get("x-ratelimit-reset") {
        if let Ok(reset_ts) = reset.as_str().trim().parse::<u64>() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            if reset_ts > now {
                return Some((reset_ts - now).clamp(1, 3600));
            }
        }
    }
    None
}

/// Execute a GitHub API request with 429 rate limit handling.
/// Retries on 429 respecting Retry-After / X-RateLimit-Reset headers.
pub async fn github_get_with_retry(url: &str, token: Option<&str>) -> Result<minreq::Response> {
    let mut rate_limit_retries = 0u32;

    loop {
        let mut req = github_get(url);
        if let Some(token) = token {
            req = req.with_header("Authorization", format!("Bearer {}", token));
        }

        let resp = req.send().with_context(|| format!("Failed to request {url}"))?;

        if resp.status_code == 429 {
            rate_limit_retries += 1;
            if rate_limit_retries > RATE_LIMIT_MAX_RETRIES {
                anyhow::bail!(
                    "GitHub API rate limit exceeded: too many 429 responses ({} retries) for {url}",
                    RATE_LIMIT_MAX_RETRIES
                );
            }
            if let Some(wait_secs) = rate_limit_wait_seconds(&resp) {
                eprintln!(
                    "GitHub API rate limited (429) for {url} — waiting {}s (retry {}/{})",
                    wait_secs, rate_limit_retries, RATE_LIMIT_MAX_RETRIES
                );
                tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                continue;
            }
            let backoff = 1000_u64 * 2_u64.pow(rate_limit_retries - 1);
            let backoff = backoff.min(30_000);
            eprintln!(
                "GitHub API rate limited (429) for {url} — no Retry-After header, backing off {}ms (retry {}/{})",
                backoff, rate_limit_retries, RATE_LIMIT_MAX_RETRIES
            );
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            continue;
        }

        // 401 means the token is invalid or missing — fail fast with a clear
        // message instead of retrying forever.
        if resp.status_code == 401 {
            if token.is_some() {
                anyhow::bail!(
                    "GitHub API returned 401 Unauthorized for {url}. Your GitHub token is invalid or expired. \
                     Update it: ohub config set github_token <token>"
                );
            } else {
                anyhow::bail!(
                    "GitHub API returned 401 Unauthorized for {url}. \
                     You need a GitHub token for this action. Set one: ohub config set github_token <token>"
                );
            }
        }

        // Any other 4xx means the request itself is bad, so no point retrying.
        if (400..500).contains(&resp.status_code) {
            anyhow::bail!(
                "GitHub API error {} for {url}. Token may be invalid: ohub config set github_token <token>",
                resp.status_code
            );
        }

        return Ok(resp);
    }
}

/// The asset-name tokens that identify an architecture.
///
/// `Auto` follows the machine the binary runs on. The list is deliberately
/// generous - release assets are named by many different projects.
pub fn arch_tokens(arch: &Arch) -> &'static [&'static str] {
    match arch {
        Arch::Auto => match std::env::consts::ARCH {
            "aarch64" => &["aarch64", "arm64"],
            "x86" => &["i686", "i386", "32-bit", "32bit"],
            _ => &["x86_64", "x64", "amd64", "64-bit", "64bit", "win64", "win-x64"],
        },
        Arch::X64 => &["x86_64", "x64", "amd64", "64-bit", "64bit", "win64", "win-x64"],
        Arch::Arm64 => &["aarch64", "arm64"],
        Arch::X86 => &["i686", "i386", "32-bit", "32bit", "x86"],
    }
}

/// Whether an asset name belongs to the requested architecture.
pub fn matches_arch(asset_name: &str, arch: &Arch) -> bool {
    let name = asset_name.to_lowercase();
    if matches!(arch, Arch::X86) {
        // "x86" is a substring of "x86_64" - a 64-bit name is not a 32-bit one.
        if name.contains("x86_64")
            || name.contains("x64")
            || name.contains("amd64")
            || name.contains("64-bit")
            || name.contains("64bit")
        {
            return false;
        }
    }
    arch_tokens(arch).iter().any(|t| name.contains(t))
}

/// Registry release information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryRelease {
    #[serde(default = "default_tag_name")]
    pub tag_name: String,
    pub name: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    pub assets: Vec<RegistryAsset>,
    pub zipball_url: String,
    pub tarball_url: String,
    /// The published sha256 of the asset, when the registry has one.
    /// crates.io publishes it; GitHub keeps it in the release digest instead.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Declared dependencies (owner/repo) from a manifest sidecar asset
    /// (e.g. `obtainhub-deps.json` in the release). Auto-installed on install/update.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

fn default_tag_name() -> String {
    "unknown".to_string()
}

/// Registry asset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    pub content_type: Option<String>,
}

/// Registry type enumeration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Registry {
    GitHub(GitHubRegistry),
    CratesIo(CratesIoRegistry),
    Generic(GenericHttpRegistry),
}

impl Registry {

    pub async fn fetch_latest_release(
        &self,
        package_name: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        match self {
            Registry::GitHub(r) => r.fetch_latest_release(package_name, token).await,
            Registry::CratesIo(r) => r.fetch_latest_release(package_name, token).await,
            Registry::Generic(r) => r.fetch_latest_release(package_name, token).await,
        }
    }

    /// Latest release including pre-releases. Only GitHub has the concept;
    /// other registries delegate to `fetch_latest_release`.
    pub async fn fetch_latest_release_including_prerelease(
        &self,
        package_name: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        match self {
            Registry::GitHub(r) => r.fetch_latest_release_including_prerelease(package_name, token).await,
            Registry::CratesIo(r) => r.fetch_latest_release(package_name, token).await,
            Registry::Generic(r) => r.fetch_latest_release(package_name, token).await,
        }
    }
    
    pub async fn fetch_release_by_tag(
        &self,
        package_name: &str,
        tag: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        match self {
            Registry::GitHub(r) => r.fetch_release_by_tag(package_name, tag, token).await,
            Registry::CratesIo(r) => r.fetch_release_by_tag(package_name, tag, token).await,
            Registry::Generic(r) => r.fetch_release_by_tag(package_name, tag, token).await,
        }
    }
    
    pub fn select_asset(&self, release: &RegistryRelease, arch: &Arch, preferred: Option<&str>) -> Result<RegistryAsset> {
        match self {
            Registry::GitHub(r) => r.select_asset(release, arch, preferred),
            Registry::CratesIo(r) => r.select_asset(release, arch, preferred),
            Registry::Generic(r) => r.select_asset(release, arch, preferred),
        }
    }
    
    pub async fn download_asset(
        &self,
        asset: &RegistryAsset,
        dest: &std::path::Path,
        token: Option<&str>,
        config: &ConfigManager,
    ) -> Result<()> {
        match self {
            Registry::GitHub(r) => r.download_asset(asset, dest, token, config).await,
            Registry::CratesIo(r) => r.download_asset(asset, dest, token, config).await,
            Registry::Generic(r) => r.download_asset(asset, dest, token, config).await,
        }
    }
}

/// GitHub registry implementation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubRegistry;

impl GitHubRegistry {
    pub fn new() -> Self {
        Self
    }
    
    fn get_repo_from_package(package_name: &str) -> String {
        package_name.to_string()
    }
}

impl GitHubRegistry {
    pub async fn fetch_latest_release(
        &self,
        package_name: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let repo = Self::get_repo_from_package(package_name);
        let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
        let resp = github_get_with_retry(&url, token).await?;
        let mut release: RegistryRelease = resp.json()?;

        // Look for an obtainhub-deps.json manifest asset that lists
        // dependency repos (owner/repo) to auto-install.
        if let Some(dep_asset) = release
            .assets
            .iter()
            .find(|a| a.name == "obtainhub-deps.json")
        {
            if let Ok(dep_resp) = github_get_with_retry(&dep_asset.browser_download_url, token).await {
                if dep_resp.status_code == 200 {
                    if let Ok(deps) = dep_resp.json::<Vec<String>>() {
                        release.dependencies = deps;
                    }
                }
            }
        }

        Ok(release)
    }

    pub async fn fetch_release_by_tag(
        &self,
        package_name: &str,
        tag: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let repo = Self::get_repo_from_package(package_name);
        let url = format!("https://api.github.com/repos/{}/releases/tags/{}", repo, tag);
        let resp = github_get_with_retry(&url, token).await?;
        let release: RegistryRelease = resp.json()?;
        Ok(release)
    }

    /// Latest release including pre-releases. `releases/latest` excludes
    /// pre-releases, so list them all and take the first (GitHub sorts by
    /// release date, newest first). Used when the caller passed `--prerelease`.
    pub async fn fetch_latest_release_including_prerelease(
        &self,
        package_name: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let repo = Self::get_repo_from_package(package_name);
        let url = format!("https://api.github.com/repos/{}/releases", repo);
        let resp = github_get_with_retry(&url, token).await?;
        let releases: Vec<RegistryRelease> = resp.json()?;
        releases
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No releases found for {}", package_name))
    }
    
    pub fn select_asset(&self, release: &RegistryRelease, arch: &Arch, preferred: Option<&str>) -> Result<RegistryAsset> {
        // If caller specified a preferred asset name, use it directly.
        if let Some(name) = preferred {
            if let Some(asset) = release.assets.iter().find(|a| a.name == name) {
                return Ok(asset.clone());
            }
        }
        let target_os = std::env::consts::OS;

        for asset in &release.assets {
            let name = asset.name.to_lowercase();
            let os_match = (target_os == "windows" && (name.ends_with(".zip") || name.ends_with(".exe")))
                || (target_os == "linux" && (name.ends_with(".tar.gz") || name.ends_with(".tar.xz") || name.ends_with(".AppImage")))
                || (target_os == "macos" && (name.ends_with(".tar.gz") || name.ends_with(".dmg") || name.ends_with(".zip")));
            if os_match && matches_arch(&name, arch) {
                return Ok(asset.clone());
            }
        }

        let zipball_asset = RegistryAsset {
            name: format!("{}.zip", release.tag_name),
            browser_download_url: release.zipball_url.clone(),
            size: 0,
            content_type: Some("application/zip".to_string()),
        };
        Ok(zipball_asset)
    }
    
    pub async fn download_asset(
        &self,
        asset: &RegistryAsset,
        dest: &std::path::Path,
        token: Option<&str>,
        config: &ConfigManager,
    ) -> Result<()> {
        crate::core::download::to_file(
            &crate::core::download::Download {
                url: &asset.browser_download_url,
                dest,
                token,
                label: &asset.name,
                size: Some(asset.size),
                quiet: false,
                overall_timeout_secs: None,
                parallel_chunks: 4,
                expected_checksum: None,
            },
            config,
        )
        .await
    }
}

/// Fetch the latest GitHub release for a repo, returning `None` if the repo
/// has no releases (HTTP 404). Uses `github_get_with_retry` internally so
/// HTTP 429 rate-limit responses are retried with backoff. Other non-2xx
/// responses are returned as errors.
pub async fn fetch_latest_release_optional(
    repo: &str,
    token: Option<&str>,
) -> Result<Option<RegistryRelease>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let resp = github_get_with_retry(&url, token).await?;

    if resp.status_code == 404 {
        return Ok(None);
    }

    if !(resp.status_code >= 200 && resp.status_code < 300) {
        anyhow::bail!("GitHub API error: {}", resp.status_code);
    }

    let release: RegistryRelease = resp.json()?;
    Ok(Some(release))
}

/// Fetch the latest GitHub release for a repo, returning `None` if the repo
/// has no releases (HTTP 404). Retries on network/429/5xx errors via
/// `execute_with_retry`. Shared by `ohub check`, `ohub install`, `ohub update`,
/// `ohub rollback`, and the WebUI install/update endpoints.
pub async fn fetch_github_latest_release(
    repo: &str,
    token: Option<&str>,
    retry_config: &crate::utils::retry::RetryConfig,
) -> Result<Option<RegistryRelease>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let token_clone = token.map(|s| s.to_string());

    let result = crate::utils::retry::execute_with_retry(
        retry_config,
        move || {
            let url = url.clone();
            let token = token_clone.clone();
            async move {
                let mut req = github_get(&url);
                if let Some(token) = token {
                    req = req.with_header("Authorization", format!("Bearer {token}"));
                }
                let resp = req.send()?;

                if resp.status_code == 404 {
                    return Ok(None);
                }

                if resp.status_code == 403 {
                    return Err(anyhow::anyhow!(
                        "GitHub API rate limited or access denied (403). Set a token: ohub config set github_token <token>"
                    ));
                }

                if !(resp.status_code >= 200 && resp.status_code < 300) {
                    return Err(anyhow::anyhow!("GitHub API error: {}", resp.status_code));
                }

                let release: RegistryRelease = resp.json()?;
                Ok(Some(release))
            }
        },
        "fetch_github_latest_release",
    )
    .await?;

    Ok(result)
}

/// Fetch a GitHub release by tag, returning `None` if the tag does not exist.
/// Retries on network/429/5xx errors via `execute_with_retry`. Shared by
/// `ohub rollback`, `ohub install --version`, `ohub update`, and WebUI.
pub async fn fetch_github_release_by_tag(
    repo: &str,
    tag: &str,
    token: Option<&str>,
    retry_config: &crate::utils::retry::RetryConfig,
) -> Result<Option<RegistryRelease>> {
    let url = format!("https://api.github.com/repos/{}/releases/tags/{}", repo, tag);
    let token_clone = token.map(|s| s.to_string());

    let result = crate::utils::retry::execute_with_retry(
        retry_config,
        move || {
            let url = url.clone();
            let token = token_clone.clone();
            async move {
                let mut req = github_get(&url);
                if let Some(token) = token {
                    req = req.with_header("Authorization", format!("Bearer {token}"));
                }
                let resp = req.send()?;

                if resp.status_code == 404 {
                    return Ok(None);
                }

                if resp.status_code == 403 {
                    return Err(anyhow::anyhow!(
                        "GitHub API rate limited or access denied (403). Set a token: ohub config set github_token <token>"
                    ));
                }

                if !(resp.status_code >= 200 && resp.status_code < 300) {
                    return Err(anyhow::anyhow!("GitHub API error: {}", resp.status_code));
                }

                let release: RegistryRelease = resp.json()?;
                Ok(Some(release))
            }
        },
        "fetch_github_release_by_tag",
    )
    .await?;

    Ok(result)
}

/// Crates.io registry implementation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CratesIoRegistry;

impl CratesIoRegistry {
    pub fn new() -> Self {
        Self
    }
}

impl CratesIoRegistry {
    pub async fn fetch_latest_release(
        &self,
        package_name: &str,
        _token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let url = format!("https://crates.io/api/v1/crates/{}", package_name);
        let resp = github_get(&url)
            .send()?;
        
        #[derive(Deserialize)]
        struct CrateResponse {
            crate_info: CrateInfo,
            versions: Vec<CrateVersion>,
        }
        
        #[derive(Deserialize)]
        struct CrateInfo {
            #[allow(dead_code)]
            name: String,
            max_version: String,
        }
        
        #[derive(Deserialize)]
        struct CrateVersion {
            num: String,
            downloads: Vec<CrateDownload>,
            /// The sha256 of the .crate file, published by crates.io.
            #[serde(default)]
            checksum: Option<String>,
        }
        
        #[derive(Deserialize)]
        struct CrateDownload {
            url: String,
        }
        
        let resp: CrateResponse = resp.json()?;
        
        let latest_version = &resp.versions.iter()
            .find(|v| v.num == resp.crate_info.max_version)
            .context("Version not found")?;
        
        let download_url = latest_version.downloads.first()
            .map(|d| d.url.clone())
            .unwrap_or_else(|| format!("https://crates.io/api/v1/crates/{}/{}/download", package_name, resp.crate_info.max_version));
        
        let asset = RegistryAsset {
            name: format!("{}-{}.crate", package_name, resp.crate_info.max_version),
            browser_download_url: download_url,
            size: 0,
            content_type: Some("application/octet-stream".to_string()),
        };
        
        Ok(RegistryRelease {
            tag_name: format!("v{}", resp.crate_info.max_version),
            name: Some(package_name.to_string()),
            prerelease: false,
            draft: false,
            assets: vec![asset],
            zipball_url: String::new(),
            tarball_url: String::new(),
            checksum: latest_version.checksum.clone(),
            dependencies: Vec::new(),
        })
    }

    pub async fn fetch_release_by_tag(
        &self,
        package_name: &str,
        tag: &str,
        _token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let version = tag.trim_start_matches('v');
        let url = format!("https://crates.io/api/v1/crates/{}/{}", package_name, version);
        let resp = github_get(&url)
            .send()?;
        
        #[derive(Deserialize)]
        struct VersionResponse {
            version: CrateVersionDetail,
        }
        
        #[derive(Deserialize)]
        struct CrateVersionDetail {
            #[allow(dead_code)]
            num: String,
            downloads: Vec<CrateDownload>,
            /// The sha256 of the .crate file, published by crates.io.
            #[serde(default)]
            checksum: Option<String>,
        }
        
        #[derive(Deserialize)]
        struct CrateDownload {
            url: String,
        }
        
        let resp: VersionResponse = resp.json()?;
        
        let download_url = resp.version.downloads.first()
            .map(|d| d.url.clone())
            .unwrap_or_else(|| format!("https://crates.io/api/v1/crates/{}/{}/download", package_name, version));
        
        let asset = RegistryAsset {
            name: format!("{}-{}.crate", package_name, version),
            browser_download_url: download_url,
            size: 0,
            content_type: Some("application/octet-stream".to_string()),
        };
        
        Ok(RegistryRelease {
            tag_name: format!("v{}", version),
            name: Some(package_name.to_string()),
            prerelease: false,
            draft: false,
            assets: vec![asset],
            zipball_url: String::new(),
            tarball_url: String::new(),
            checksum: resp.version.checksum.clone(),
            dependencies: Vec::new(),
        })
    }

    pub fn select_asset(&self, release: &RegistryRelease, _arch: &Arch, preferred: Option<&str>) -> Result<RegistryAsset> {
        if let Some(name) = preferred {
            if let Some(asset) = release.assets.iter().find(|a| a.name == name) {
                return Ok(asset.clone());
            }
        }
        release.assets.first().cloned()
            .ok_or_else(|| anyhow::anyhow!("No assets available"))
    }
    
    pub async fn download_asset(
        &self,
        asset: &RegistryAsset,
        dest: &std::path::Path,
        _token: Option<&str>,
        config: &ConfigManager,
    ) -> Result<()> {
        // The GitHub token is not sent to crates.io. It is a GitHub credential
        // and crates.io has no use for it.
        crate::core::download::to_file(
            &crate::core::download::Download {
                url: &asset.browser_download_url,
                dest,
                token: None,
                label: &asset.name,
                size: Some(asset.size),
                quiet: false,
                overall_timeout_secs: None,
                parallel_chunks: 4,
                expected_checksum: None,
            },
            config,
        )
        .await
    }
}

/// Generic HTTP registry for custom sources
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenericHttpRegistry {
    base_url: String,
}

impl GenericHttpRegistry {
    pub fn new(base_url: String) -> Self {
        Self { base_url }
    }
}

impl GenericHttpRegistry {
    pub async fn fetch_latest_release(
        &self,
        package_name: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let url = format!("{}/packages/{}/latest", self.base_url, package_name);
        let mut req = github_get(&url);
        if let Some(token) = token {
            req = req.with_header("Authorization", format!("Bearer {}", token));
        }
        let resp: RegistryRelease = req.send()?.json()?;
        Ok(resp)
    }
    
    pub async fn fetch_release_by_tag(
        &self,
        package_name: &str,
        tag: &str,
        token: Option<&str>,
    ) -> Result<RegistryRelease> {
        let url = format!("{}/packages/{}/versions/{}", self.base_url, package_name, tag);
        let mut req = github_get(&url);
        if let Some(token) = token {
            req = req.with_header("Authorization", format!("Bearer {}", token));
        }
        let resp: RegistryRelease = req.send()?.json()?;
        Ok(resp)
    }
    
    pub fn select_asset(&self, release: &RegistryRelease, _arch: &Arch, preferred: Option<&str>) -> Result<RegistryAsset> {
        if let Some(name) = preferred {
            if let Some(asset) = release.assets.iter().find(|a| a.name == name) {
                return Ok(asset.clone());
            }
        }
        release.assets.first().cloned()
            .ok_or_else(|| anyhow::anyhow!("No assets available"))
    }
    
    pub async fn download_asset(
        &self,
        asset: &RegistryAsset,
        dest: &std::path::Path,
        token: Option<&str>,
        config: &ConfigManager,
    ) -> Result<()> {
        crate::core::download::to_file(
            &crate::core::download::Download {
                url: &asset.browser_download_url,
                dest,
                token,
                label: &asset.name,
                size: Some(asset.size),
                quiet: false,
                overall_timeout_secs: None,
                parallel_chunks: 4,
                expected_checksum: None,
            },
            config,
        )
        .await
    }
}

/// Factory for creating registry instances
pub fn create_registry(source: &crate::core::config::ManifestSource) -> Registry {
    match source.registry_type.as_str() {
        "github" => Registry::GitHub(GitHubRegistry::new()),
        "github-packages" => Registry::GitHub(GitHubRegistry::new()),
        "crates-io" => Registry::CratesIo(CratesIoRegistry::new()),
        "generic" => Registry::Generic(GenericHttpRegistry::new(source.url.clone())),
        _ => Registry::Generic(GenericHttpRegistry::new(source.url.clone())),
    }
}

/// The release notes (body) of a repo's latest GitHub release.
///
/// Shared by the TUI and by the `check --notes` / `update --notes` flags. The
/// TUI used to own a private copy, which left the CLI flags with nothing to
/// call - they were accepted and did nothing.
pub async fn fetch_release_notes(
    repo: &str,
    token: Option<&str>,
    retry_config: &crate::utils::retry::RetryConfig,
) -> Result<Option<String>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let token_clone = token.map(|s| s.to_string());

    let result = crate::utils::retry::execute_with_retry(
        retry_config,
        || {
            let url = url.clone();
            let token = token_clone.clone();
            async move {
                let mut req = github_get(&url);
                if let Some(token) = token {
                    req = req.with_header("Authorization", format!("Bearer {}", token));
                }
                let resp = req.send()?;

                if resp.status_code == 404 {
                    return Ok(None);
                }
                if resp.status_code == 403 {
                    return Err(anyhow::anyhow!(
                        "GitHub API rate limited or access denied (403). Set a token: ohub config set github_token <token>"
                    ));
                }
                if !(resp.status_code >= 200 && resp.status_code < 300) {
                    return Err(anyhow::anyhow!("GitHub API error: {}", resp.status_code));
                }

                let body = resp.as_bytes().to_vec();
                if body.is_empty() {
                    return Ok(None);
                }
                let json: serde_json::Value = serde_json::from_slice(&body)?;
                Ok(json["body"].as_str().map(|s| s.to_string()))
            }
        },
        "fetch_release_notes",
    )
    .await?;

    Ok(result)
}

/// The release notes of a repo's latest release, as a printable block.
///
/// One place for the format, so `check --notes` and `update --notes` print
/// the same thing.
pub async fn release_notes_block(
    repo: &str,
    token: Option<&str>,
    retry_config: &crate::utils::retry::RetryConfig,
) -> String {
    format_release_notes(repo, fetch_release_notes(repo, token, retry_config).await)
}

/// Format a release-notes result for display.
pub fn format_release_notes(repo: &str, notes: Result<Option<String>>) -> String {
    match notes {
        Ok(Some(notes)) => format!("--- {repo} release notes ---\n{notes}\n"),
        Ok(None) => format!("{repo}: no release notes\n"),
        Err(e) => format!("{repo}: could not fetch the release notes: {e}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_notes_cover_present_absent_and_failed() {
        assert_eq!(
            format_release_notes("a/b", Ok(Some("what changed".to_string()))),
            "--- a/b release notes ---\nwhat changed\n"
        );
        assert_eq!(
            format_release_notes("a/b", Ok(None)),
            "a/b: no release notes\n"
        );
        assert_eq!(
            format_release_notes("a/b", Err(anyhow::anyhow!("rate limited"))),
            "a/b: could not fetch the release notes: rate limited\n"
        );
    }

    #[test]
    fn arch_matching_separates_32_and_64_bit_names() {
        // "x86" is a substring of "x86_64", so a 64-bit name must not match x86.
        assert!(matches_arch("app-x86_64.zip", &Arch::X64));
        assert!(!matches_arch("app-x86_64.zip", &Arch::X86));
        assert!(matches_arch("app-x64.zip", &Arch::X64));
        assert!(!matches_arch("app-x64.zip", &Arch::X86));
        assert!(matches_arch("app-i686.zip", &Arch::X86));
        assert!(!matches_arch("app-i686.zip", &Arch::X64));
        assert!(matches_arch("app-arm64.zip", &Arch::Arm64));
        assert!(!matches_arch("app-arm64.zip", &Arch::X64));
        assert!(matches_arch("app-win64.zip", &Arch::X64));
    }
}