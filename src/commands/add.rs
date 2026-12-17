use crate::core::{ConfigManager, StateManager, find_entry_for_repo, scan_uninstall_entries};
use crate::cli::{AddArgs, AddType};
use crate::commands::check::read_exe_version;
use crate::utils::retry::{execute_with_retry, RetryConfig};
use anyhow::Result;
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;
use tracing::info;
use walkdir::WalkDir;

pub async fn execute(args: AddArgs, config: &mut ConfigManager, state: &mut StateManager, retry_config: &RetryConfig) -> Result<()> {
    info!("Adding {} to management (type: {:?})", args.repo, args.add_type);

    let install_dir = config.get().install_dir.clone();
    let repo_name = args.name.unwrap_or_else(|| args.repo.split('/').next_back().unwrap_or(&args.repo).to_string());
    // Prefer the app's real location on disk - Windows knows where its own
    // installer put it. Fall back to ObtainHub's managed folder.
    let install_path = match &args.path {
        Some(p) => PathBuf::from(p),
        None => {
            let entries = scan_uninstall_entries();
            find_entry_for_repo(&entries, &args.repo, None)
                .and_then(|e| e.install_dir())
                .unwrap_or_else(|| install_dir.join(&repo_name))
        }
    };

    // Handle different add types
    match args.add_type {
        AddType::Github => {
            // Check if GitHub repository exists before adding
            let token_owned = config.github_token();
            let token = token_owned.as_deref();
            let repo_exists = execute_with_retry(retry_config, || {
                let repo = args.repo.clone();
                let token = token.map(|s| s.to_string());
                async move {
                    let url = format!("https://api.github.com/repos/{}", repo);
                    let mut req = crate::core::registries::github_get(&url);
                    if let Some(token) = token {
                        req = req.with_header("Authorization", format!("Bearer {}", token));
                    }
                    let resp = req.send()?;

                    if resp.status_code == 403 {
                        return Err(anyhow::anyhow!(
                            "GitHub API rate limited or access denied (403). Set a token: ohub config set github_token <token>"
                        ));
                    }

                    Ok(resp.status_code >= 200 && resp.status_code < 300)
                }
            }, "check_repo").await?;

            if !repo_exists {
                anyhow::bail!("Repository '{}' not found on GitHub. Please verify the owner/repo name.", args.repo);
            }

            // Standard GitHub repo add
            // Only ask before creating a folder inside ObtainHub's own tree.
            // A real app folder is expected to exist already.
            if install_path.exists() && !args.yes && install_path.starts_with(&install_dir) {
                println!("Path {} already exists. Add anyway? [y/N] ", install_path.display());
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                if !input.trim().eq_ignore_ascii_case("y") {
                    println!("Cancelled");
                    return Ok(());
                }
            }
            
            fs::create_dir_all(&install_path)?;
            
            let repo = crate::core::state::InstalledRepo {
                repo: args.repo.clone(),
                version: "unknown".to_string(),
                install_path: install_path.clone(),
                installed_at: chrono::Utc::now(),
                updated_at: None,
                checksum: None,
                metadata: serde_json::Value::Null,
                previous_version: None,
                previous_install_path: None,
                dependencies: Vec::new(),
                is_dependency: false,
                ..Default::default()
            };
            
            state.add_installed(repo);
            state.save()?;
            
            println!("Added {} to management at {}", args.repo, install_path.display());
            println!("Run 'ohub install {}' to download and install the repository", args.repo);
            
            // Also register the repo as a manifest source if requested
            if args.as_source {
                let src = crate::core::config::ManifestSource {
                    name: repo_name.clone(),
                    url: args.repo.clone(),
                    enabled: true,
                    headers: std::collections::HashMap::new(),
                    src_type: "github".to_string(),
                    hooks: std::collections::HashMap::new(),
                    priority: None,
                    auto_sync: false,
                    registry_type: "github".to_string(),
                    package_name: Some(args.repo.clone()),
                };
                config.get_mut().manifest_sources.push(src);
                config.save()?;
                println!("Registered '{}' as a manifest source", repo_name);
            }
        }
        AddType::Zip => {
            // A local archive: extract it into the managed tree and track it.
            let archive = PathBuf::from(&args.repo);
            if !archive.exists() {
                anyhow::bail!("Archive '{}' does not exist.", args.repo);
            }
            let dest = args
                .location
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| install_dir.join("portable").join(&repo_name));
            if dest.exists() {
                anyhow::bail!(
                    "Destination {} already exists - remove it or pick another --location.",
                    dest.display()
                );
            }
            let bytes = fs::read(&archive)?;
            let file_name = archive
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            crate::core::assets::extract_archive(&file_name, &bytes, &dest)?;
            println!("Extracted {} to {}", archive.display(), dest.display());

            let repo = crate::core::state::InstalledRepo {
                repo: args.repo.clone(),
                version: "local".to_string(),
                install_path: dest.clone(),
                installed_at: chrono::Utc::now(),
                updated_at: None,
                checksum: None,
                metadata: serde_json::Value::Null,
                previous_version: None,
                previous_install_path: None,
                dependencies: Vec::new(),
                is_dependency: false,
                is_folder_app: true,
                ..Default::default()
            };

            state.add_installed(repo);
            state.save()?;

            println!("Added {} to management at {}", args.repo, dest.display());
        }
        AddType::Folder => {
            let folder_path = PathBuf::from(&args.repo);

            if !folder_path.exists() {
                anyhow::bail!("Folder '{}' does not exist.", args.repo);
            }

            if !folder_path.is_dir() {
                anyhow::bail!("'{}' is not a directory.", args.repo);
            }

            let shim_dir = &config.get().shim_dir;
            fs::create_dir_all(shim_dir)?;

            // Determine walk depth: recursive or top-level only
            let walker = if args.recursive {
                WalkDir::new(&folder_path).into_iter()
            } else {
                WalkDir::new(&folder_path).max_depth(1).into_iter()
            };

            let mut added_repos: Vec<crate::core::state::InstalledRepo> = Vec::new();
            let mut found_count = 0;

            for entry in walker.filter_map(|e| e.ok()) {
                let path = entry.path();

                if !path.is_file() {
                    continue;
                }

                let is_executable: bool = {
        #[cfg(windows)]
        {
            path.extension().map(|e| e == "exe").unwrap_or(false)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match fs::metadata(path) {
                Ok(metadata) => metadata.mode() & 0o111 != 0,
                Err(_) => false,
            }
        }
    };

                if !is_executable {
                    continue;
                }

                let exe_name = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let shim_name = exe_name.clone();

                // Skip if shim already exists — never silently overwrite.
                let shim_exists = {
                    #[cfg(windows)]
                    {
                        shim_dir.join(format!("{}.bat", shim_name)).exists()
                    }
                    #[cfg(unix)]
                    {
                        shim_dir.join(&shim_name).exists()
                    }
                };
                if shim_exists {
                    println!("Skipping shim (already exists): {}", shim_name);
                    continue;
                }

                // Create shim
                #[cfg(windows)]
                {
                    let bat_path = shim_dir.join(format!("{}.bat", shim_name));
                    let bat_content = format!("@echo off\n\"{}\" %*\n", path.display());
                    fs::write(&bat_path, bat_content)?;
                    println!("Created shim: {} -> {}", bat_path.display(), path.display());
                }

                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let sh_path = shim_dir.join(&shim_name);
                    let sh_content = format!("#!/bin/sh\n\"{}\" \"$@\"\n", path.display());
                    fs::write(&sh_path, &sh_content)?;
                    let mut perms = fs::metadata(&sh_path)?.permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&sh_path, perms)?;
                    println!("Created shim: {} -> {}", sh_path.display(), path.display());
                }

                // Build metadata for linked repo / folder info
                let metadata = if let Some(repo_link) = &args.repo_arg {
                    serde_json::json!({
                        "linked_repo": repo_link,
                        "folder_path": folder_path.display().to_string(),
                        "exe_path": path.display().to_string(),
                        "app_type": "portable_folder"
                    })
                } else {
                    serde_json::json!({
                        "folder_path": folder_path.display().to_string(),
                        "exe_path": path.display().to_string(),
                        "app_type": "portable_folder"
                    })
                };

                // Build a unique repo key: use parent dir + exe name to avoid
                // collisions when two folders have the same exe name.
                let repo_key = if let Some(parent) = path.parent() {
                    let parent_name = parent.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    format!("{}/{}", parent_name, exe_name)
                } else {
                    exe_name.clone()
                };
                // Check for collision with existing repo key
                if state.get_installed(&repo_key).is_some() {
                    anyhow::bail!(
                        "App '{}' is already managed. A different app with the same name already exists. \
                         Remove it first with 'ohub remove {}' or use --name to give this one a unique name.",
                        repo_key, repo_key
                    );
                }

                added_repos.push(crate::core::state::InstalledRepo {
                    repo: repo_key.clone(),
                    version: read_exe_version(path).unwrap_or_else(|| "unknown".to_string()),
                    install_path: path.to_path_buf(),
                    installed_at: file_time(path),
                    updated_at: None,
                    checksum: None,
                    metadata,
                    previous_version: None,
                    previous_install_path: None,
                    dependencies: Vec::new(),
                    is_dependency: false,
                    is_folder_app: true,
                    ..Default::default()
                });

                println!("Added '{}' to management.", exe_name);
                found_count += 1;
            }

            // Save state once for all added repos
            for repo_entry in added_repos {
                state.add_installed(repo_entry);
            }
            state.save()?;

            if found_count == 0 {
                println!("No executable files found in '{}'.", args.repo);
            } else {
                println!(
                    "Found {} executable(s). Add {} to your PATH to use them from anywhere.",
                    found_count,
                    shim_dir.display()
                );
            }
        }
        AddType::Shim => {
            // Create a single shim for an existing executable.
            let exe_path = PathBuf::from(&args.repo);
            if !exe_path.exists() {
                anyhow::bail!("Executable '{}' does not exist.", args.repo);
            }
            if !exe_path.is_file() {
                anyhow::bail!("'{}' is not a file.", args.repo);
            }

            let shim_dir = &config.get().shim_dir;
            fs::create_dir_all(shim_dir)?;

            let exe_name = exe_path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();

            // Skip if shim already exists — never silently overwrite.
            let shim_exists = {
                #[cfg(windows)]
                {
                    shim_dir.join(format!("{}.bat", exe_name)).exists()
                }
                #[cfg(unix)]
                {
                    shim_dir.join(&exe_name).exists()
                }
            };
            if shim_exists {
                anyhow::bail!("Shim already exists: {}. Remove it first or choose a different name.", exe_name);
            }

            #[cfg(windows)]
            {
                let bat_path = shim_dir.join(format!("{}.bat", exe_name));
                let bat_content = format!("@echo off\n\"{}\" %*\n", exe_path.display());
                fs::write(&bat_path, bat_content)?;
                println!("Created shim: {} -> {}", bat_path.display(), exe_path.display());
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let sh_path = shim_dir.join(&exe_name);
                let sh_content = format!("#!/bin/sh\n\"{}\" \"$@\"\n", exe_path.display());
                fs::write(&sh_path, &sh_content)?;
                let mut perms = fs::metadata(&sh_path)?.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&sh_path, perms)?;
                println!("Created shim: {} -> {}", sh_path.display(), exe_path.display());
            }

            let metadata = serde_json::json!({
                "exe_path": exe_path.display().to_string(),
                "app_type": "shim"
            });

            state.add_installed(crate::core::state::InstalledRepo {
                repo: format!("shim/{}", exe_name),
                version: "unknown".to_string(),
                install_path: exe_path,
                installed_at: chrono::Utc::now(),
                updated_at: None,
                checksum: None,
                metadata,
                previous_version: None,
                previous_install_path: None,
                dependencies: Vec::new(),
                is_dependency: false,
                ..Default::default()
            });
            state.save()?;
        }
    }
    
    Ok(())
}

/// Get the file's creation time (or modification time as fallback) as a DateTime<Utc>.
pub(crate) fn file_time(path: &std::path::Path) -> chrono::DateTime<chrono::Utc> {
    match std::fs::metadata(path) {
        Ok(m) => {
            let time = m.created().or_else(|_| m.modified()).unwrap_or(SystemTime::now());
            chrono::DateTime::<chrono::Utc>::from(time)
        }
        Err(_) => chrono::Utc::now(),
    }
}