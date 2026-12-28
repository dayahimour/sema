//! Managed Git worktree helpers for optional isolated parallel agent execution (`sema worktree`).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Validates a worktree task name (alphanumeric, `-`, `_`, `/`).
pub fn validate_task_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.starts_with('/')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("invalid worktree task name '{name}': use letters, digits, '-', '_', or '.'");
    }
    Ok(trimmed.to_string())
}

/// Computes the sibling worktree directory path (`<parent>/<repo>-wt-<task>`).
pub fn worktree_dir_for(repo_root: &Path, task_name: &str) -> Result<PathBuf> {
    let repo_name = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .context("cannot determine repository directory name")?;
    let parent = repo_root
        .parent()
        .context("repository root has no parent directory")?;
    Ok(parent.join(format!("{repo_name}-wt-{task_name}")))
}

/// Creates a sibling Git worktree on branch `sema/<task_name>`.
pub fn create_worktree(
    repo_root: &Path,
    task_name: &str,
    base_ref: Option<&str>,
) -> Result<PathBuf> {
    let safe_name = validate_task_name(task_name)?;
    let target_dir = worktree_dir_for(repo_root, &safe_name)?;
    let branch_name = format!("sema/{safe_name}");

    let mut args = vec!["worktree", "add", "-b", &branch_name];
    let target_str = target_dir.to_string_lossy().to_string();
    args.push(&target_str);
    if let Some(base) = base_ref {
        args.push(base);
    }

    run_git_checked(repo_root, &args)?;
    Ok(target_dir)
}

/// Prints `git worktree list` for `repo_root`.
pub fn list_worktrees(repo_root: &Path) -> Result<String> {
    run_git_checked(repo_root, &["worktree", "list"])
}

/// Merges branch `sema/<task_name>` into the currently checked-out branch in `repo_root`.
pub fn merge_worktree(repo_root: &Path, task_name: &str, remove_after: bool) -> Result<()> {
    let safe_name = validate_task_name(task_name)?;
    let branch_name = format!("sema/{safe_name}");
    run_git_checked(repo_root, &["merge", "--no-ff", &branch_name])?;

    if remove_after {
        remove_worktree(repo_root, &safe_name, false)?;
    }
    Ok(())
}

/// Removes a managed sibling Git worktree and deletes its `sema/<task_name>` branch.
pub fn remove_worktree(repo_root: &Path, task_name: &str, force: bool) -> Result<()> {
    let safe_name = validate_task_name(task_name)?;
    let target_dir = worktree_dir_for(repo_root, &safe_name)?;
    let target_str = target_dir.to_string_lossy().to_string();
    let branch_name = format!("sema/{safe_name}");

    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&target_str);
    run_git_checked(repo_root, &args)?;

    let delete_flag = if force { "-D" } else { "-d" };
    let _ = run_git_checked(repo_root, &["branch", delete_flag, &branch_name]);
    Ok(())
}

fn run_git_checked(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .with_context(|| format!("failed to run git {}", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}
