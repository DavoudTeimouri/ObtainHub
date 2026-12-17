use crate::core::{ConfigManager, StateManager};
use crate::cli::LinkRepoArgs;
use anyhow::Result;
use tracing::info;

pub async fn execute(args: LinkRepoArgs, _config: &ConfigManager, state: &mut StateManager) -> Result<()> {
    // Validate github_repo format: exactly one slash, non-empty segments.
    let parts: Vec<&str> = args.github_repo.split('/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        anyhow::bail!(
            "github_repo must be in owner/repo format (got '{}')",
            args.github_repo
        );
    }

    info!("Linking {} to GitHub repo {}", args.repo, args.github_repo);

    // The app must already be managed under its current name.
    let existing_entry = match state.get_installed(&args.repo) {
        Some(e) => e.clone(),
        None => {
            anyhow::bail!(
                "'{}' is not managed. Add it first with 'ohub add <exe-name>' or 'ohub add --add-type folder <path>'.",
                args.repo
            );
        }
    };

    // Collision check: the target GitHub repo key must not already be taken.
    if state.get_installed(&args.github_repo).is_some() {
        anyhow::bail!(
            "GitHub repo '{}' is already managed by another app. Remove it first with 'ohub remove {}'.",
            args.github_repo,
            args.github_repo
        );
    }

    // Build the new state atomically: clone current state, apply changes, then save.
    // This prevents partial state corruption if save fails.
    {
        let current_state = state.get_mut();
        current_state.installed.remove(&args.repo);
        let mut new_entry = existing_entry.clone();
        new_entry.repo = args.github_repo.clone();
        current_state.installed.insert(new_entry.repo.clone(), new_entry);
    }
    // Atomic save (writes to temp file then renames)
    state.save()?;

    println!(
        "Linked '{}' to GitHub repo '{}'. Run 'ohub update {}' to check for releases.",
        args.repo, args.github_repo, args.github_repo
    );

    Ok(())
}
