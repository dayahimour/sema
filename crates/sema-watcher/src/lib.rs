//! Real-time debounced filesystem watcher for detecting external edits to leased files.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{RecursiveMode, Watcher};
use notify_debouncer_mini::{DebouncedEvent, Debouncer, new_debouncer};
use sema_core::{Result, SemaError};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Ignored directory components that should never trigger lease conflict alerts.
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".sema",
    "target",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".turbo",
    ".dart_tool",
    ".gradle",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".vscode",
];

/// Debounced workspace-relative file change emitted by [`WorkspaceWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsChangeEvent {
    pub workspace_root: String,
    pub rel_path: String,
}

/// Manages debounced `notify` watchers across all active Sema workspaces.
pub struct WorkspaceWatcher {
    debounce: Duration,
    event_tx: mpsc::Sender<FsChangeEvent>,
    watchers: HashMap<PathBuf, Debouncer<notify::RecommendedWatcher>>,
}

impl fmt::Debug for WorkspaceWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceWatcher")
            .field("debounce", &self.debounce)
            .field("watched_count", &self.watchers.len())
            .finish()
    }
}

impl WorkspaceWatcher {
    /// Creates a watcher sending debounced file changes to `event_tx`.
    #[must_use]
    pub fn new(debounce: Duration, event_tx: mpsc::Sender<FsChangeEvent>) -> Self {
        Self {
            debounce,
            event_tx,
            watchers: HashMap::new(),
        }
    }

    /// Starts watching `root_path` recursively if not already watched.
    pub fn watch_workspace(&mut self, root_path: &Path) -> Result<()> {
        let canonical = if root_path.exists() {
            std::fs::canonicalize(root_path)?
        } else {
            return Ok(());
        };

        if self.watchers.contains_key(&canonical) {
            return Ok(());
        }

        let root_str = canonical.to_string_lossy().to_string();
        let root_clone = canonical.clone();
        let tx = self.event_tx.clone();

        let mut debouncer = new_debouncer(
            self.debounce,
            move |result: std::result::Result<Vec<DebouncedEvent>, notify::Error>| match result {
                Ok(events) => {
                    for event in events {
                        if let Some(rel_path) = filter_and_relativize(&root_clone, &event.path) {
                            let _ = tx.try_send(FsChangeEvent {
                                workspace_root: root_str.clone(),
                                rel_path,
                            });
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err, "filesystem watcher reported an error");
                }
            },
        )
        .map_err(|err| SemaError::Io(std::io::Error::other(err.to_string())))?;

        watch_non_ignored_dirs(debouncer.watcher(), &canonical)?;

        debug!(workspace = %canonical.display(), "started filesystem watcher");
        self.watchers.insert(canonical, debouncer);
        Ok(())
    }

    /// Returns the number of currently watched workspaces.
    #[must_use]
    pub fn watched_count(&self) -> usize {
        self.watchers.len()
    }
}

/// Registers `NonRecursive` OS watches only on directories outside `IGNORED_DIRS`, avoiding
/// walking huge build/dependency trees (`target/`, `node_modules/`, `.git/`, `.dart_tool/`)
/// and keeping startup latency, RAM, and `inotify` watch usage minimal.
fn watch_non_ignored_dirs(watcher: &mut dyn Watcher, root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    let mut watched_dirs = 0usize;
    const MAX_WATCHED_DIRS: usize = 2048;

    while let Some(dir) = stack.pop() {
        if watched_dirs >= MAX_WATCHED_DIRS {
            break;
        }
        watcher
            .watch(&dir, RecursiveMode::NonRecursive)
            .map_err(|err| SemaError::Io(std::io::Error::other(err.to_string())))?;
        watched_dirs += 1;

        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if IGNORED_DIRS.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            stack.push(entry.path());
        }
    }
    Ok(())
}

/// Converts an OS path into a normalized workspace-relative path, or returns `None` if ignored.
#[must_use]
pub fn filter_and_relativize(workspace_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(workspace_root).ok()?;
    let mut segments = Vec::new();
    for comp in rel.components() {
        let part = comp.as_os_str().to_string_lossy();
        if IGNORED_DIRS.contains(&part.as_ref()) {
            return None;
        }
        segments.push(part.into_owned());
    }
    if segments.is_empty() {
        return None;
    }

    // Ignore common editor swap/temp files.
    if let Some(file_name) = segments.last()
        && (file_name.ends_with(".swp")
            || file_name.ends_with(".swo")
            || file_name.ends_with('~')
            || file_name.ends_with(".tmp")
            || file_name.starts_with(".#"))
    {
        return None;
    }

    // Skip plain directory metadata events when path still exists as a directory.
    if path.is_dir() {
        return None;
    }

    Some(segments.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_ignored_dirs_and_editor_swap_files() {
        let root = Path::new("/repo");
        assert_eq!(
            filter_and_relativize(root, Path::new("/repo/src/auth.rs")),
            Some("src/auth.rs".to_string())
        );
        assert_eq!(
            filter_and_relativize(root, Path::new("/repo/.git/index.lock")),
            None
        );
        assert_eq!(
            filter_and_relativize(root, Path::new("/repo/target/debug/sema")),
            None
        );
        assert_eq!(
            filter_and_relativize(root, Path::new("/repo/node_modules/pkg/index.js")),
            None
        );
        assert_eq!(
            filter_and_relativize(root, Path::new("/repo/src/auth.rs.swp")),
            None
        );
    }

    #[tokio::test]
    async fn detects_real_file_write_while_ignoring_git_and_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = std::fs::canonicalize(dir.path())?;
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::create_dir_all(root.join("target"))?;

        let (tx, mut rx) = mpsc::channel(64);
        let mut watcher = WorkspaceWatcher::new(Duration::from_millis(100), tx);
        watcher.watch_workspace(&root)?;
        assert_eq!(watcher.watched_count(), 1);

        // Give OS inotify a brief moment to settle, then write both ignored and tracked files.
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        std::fs::write(root.join("target/artifact.bin"), "ignored")?;
        std::fs::write(root.join("src/auth.rs"), "pub fn login() {}\n")?;

        let mut saw_auth = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
                Ok(Some(ev)) => {
                    assert!(!ev.rel_path.starts_with(".git"));
                    assert!(!ev.rel_path.starts_with("target"));
                    if ev.rel_path == "src/auth.rs" {
                        saw_auth = true;
                        break;
                    }
                }
                _ => {
                    if saw_auth {
                        break;
                    }
                }
            }
        }
        assert!(saw_auth, "expected watcher to report src/auth.rs");
        Ok(())
    }
}
