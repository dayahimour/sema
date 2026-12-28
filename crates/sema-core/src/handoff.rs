//! Git metadata enrichment and standardized Markdown rendering for Sema Handoffs.

use std::path::Path;
use std::process::Command;

use crate::ipc::ActiveServiceView;
use crate::model::Handoff;

/// Live Git context collected automatically for handoff enrichment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitContext {
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub dirty_files: Vec<String>,
    pub status_short: Vec<String>,
}

/// Inspects Git branch, HEAD short SHA, and dirty working-tree paths in `workspace_root`.
/// Fails gracefully to empty fields if `workspace_root` is not a Git repository.
#[must_use]
pub fn inspect_git_context(workspace_root: &Path) -> GitContext {
    let branch = run_git(workspace_root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let commit = run_git(workspace_root, &["rev-parse", "--short", "HEAD"]);
    let status_raw = run_git(workspace_root, &["status", "--porcelain"]);

    let mut dirty_files = Vec::new();
    let mut status_short = Vec::new();

    if let Some(raw) = status_raw {
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            status_short.push(line.to_string());
            // Format: "XY path" or "XY old -> new"
            if let Some(rest) = line.get(3..) {
                let path = rest
                    .rsplit_once(" -> ")
                    .map_or(rest, |(_, new_p)| new_p)
                    .trim()
                    .trim_matches('"');
                if !path.is_empty() {
                    dirty_files.push(path.to_string());
                }
            }
        }
    }

    GitContext {
        branch,
        commit,
        dirty_files,
        status_short,
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Renders a [`Handoff`] snapshot as clean, copy-paste-ready Markdown for `.sema/handoffs/latest.md`
/// and `sema://workspace/handoff/latest`.
#[must_use]
pub fn render_handoff_markdown(handoff: &Handoff, active_services: &[ActiveServiceView]) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str(&format!("# Handoff: {}\n\n", handoff.title));
    out.push_str(&format!("- **ID:** `{}`\n", handoff.id));
    out.push_str(&format!("- **From:** `{}`\n", handoff.from_client));
    if let Some(to) = handoff.to_client_hint.as_deref() {
        out.push_str(&format!("- **Target Client Hint:** `{to}`\n"));
    }
    if let Some(branch) = handoff.git_branch.as_deref() {
        let sha = handoff.git_commit.as_deref().unwrap_or("unknown");
        out.push_str(&format!("- **Git:** `{branch}` @ `{sha}`\n"));
    }
    out.push_str(&format!("- **Status:** `{}`\n\n", handoff.status.as_str()));

    out.push_str("## Goal\n\n");
    out.push_str(&handoff.goal);
    out.push_str("\n\n");

    if !handoff.touched_files.is_empty() {
        out.push_str("## Touched Files\n\n");
        for f in &handoff.touched_files {
            out.push_str(&format!("- `{f}`\n"));
        }
        out.push('\n');
    }

    if !handoff.completed.is_empty() {
        out.push_str("## Completed\n\n");
        for item in &handoff.completed {
            out.push_str(&format!("- [x] {item}\n"));
        }
        out.push('\n');
    }

    if !handoff.remaining.is_empty() {
        out.push_str("## Remaining Steps\n\n");
        for item in &handoff.remaining {
            out.push_str(&format!("- [ ] {item}\n"));
        }
        out.push('\n');
    }

    if !handoff.blockers.is_empty() {
        out.push_str("## Blockers & Decisions\n\n");
        for item in &handoff.blockers {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }

    if !active_services.is_empty() {
        out.push_str("## Active Background Services\n\n");
        for svc in active_services {
            out.push_str(&format!(
                "- `{}` (owner: `{}`, ports: `{:?}`)\n",
                svc.command, svc.owner, svc.ports
            ));
        }
        out.push('\n');
    }

    out.push_str("## Resume Prompt\n\n");
    out.push_str("```text\n");
    out.push_str(&handoff.resume_prompt);
    out.push_str("\n```\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HandoffStatus;

    #[test]
    fn renders_complete_markdown_handoff() {
        let handoff = Handoff {
            id: "ho_123".to_string(),
            workspace_id: "ws_1".to_string(),
            from_agent_id: None,
            from_client: "claude-code".to_string(),
            to_client_hint: Some("antigravity".to_string()),
            title: "Finish OAuth PKCE".to_string(),
            goal: "Verify code_challenge and add tests".to_string(),
            git_branch: Some("feat/pkce".to_string()),
            git_commit: Some("a1b2c3d".to_string()),
            touched_files: vec!["src/oauth.rs".to_string()],
            completed: vec!["Added verifier generator".to_string()],
            remaining: vec!["Add callback validation tests".to_string()],
            blockers: vec!["Do not refactor session store".to_string()],
            resume_prompt: "Continue PKCE callback validation in src/oauth.rs".to_string(),
            status: HandoffStatus::Open,
            picked_up_by: None,
            created_at: 1700000000,
            picked_up_at: None,
        };
        let md = render_handoff_markdown(&handoff, &[]);
        assert!(md.contains("# Handoff: Finish OAuth PKCE"));
        assert!(md.contains("`feat/pkce` @ `a1b2c3d`"));
        assert!(md.contains("- [x] Added verifier generator"));
        assert!(md.contains("- [ ] Add callback validation tests"));
        assert!(md.contains("Continue PKCE callback validation in src/oauth.rs"));
    }
}
