use std::path::{Path, PathBuf};

use crate::error::{Result, SemaError};

/// Global runtime paths for the local Sema daemon (XDG compliant).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub db_path: PathBuf,
    pub log_path: PathBuf,
    pub pid_path: PathBuf,
    pub lock_path: PathBuf,
}

impl RuntimePaths {
    /// Resolves runtime paths using environment overrides (`SEMA_STATE_DIR`, `SEMA_SOCKET_PATH`),
    /// then XDG directories (`XDG_RUNTIME_DIR`, `XDG_STATE_HOME`), falling back to `~/.local/state/sema`.
    pub fn resolve() -> Result<Self> {
        let state_dir = if let Some(dir) = std::env::var_os("SEMA_STATE_DIR") {
            PathBuf::from(dir)
        } else if let Some(xdg_state) = std::env::var_os("XDG_STATE_HOME") {
            PathBuf::from(xdg_state).join("sema")
        } else if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("sema")
        } else {
            return Err(SemaError::Config(
                "cannot resolve state directory: neither SEMA_STATE_DIR, XDG_STATE_HOME, nor HOME is set"
                    .to_string(),
            ));
        };

        let runtime_dir = if std::env::var_os("SEMA_STATE_DIR").is_some() {
            state_dir.clone()
        } else if let Some(xdg_runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            PathBuf::from(xdg_runtime).join("sema")
        } else {
            state_dir.clone()
        };

        let socket_path = if let Some(sock) = std::env::var_os("SEMA_SOCKET_PATH") {
            PathBuf::from(sock)
        } else {
            runtime_dir.join("daemon.sock")
        };

        Ok(Self {
            db_path: state_dir.join("sema.db"),
            log_path: state_dir.join("daemon.log"),
            pid_path: runtime_dir.join("daemon.pid"),
            lock_path: runtime_dir.join("daemon.lock"),
            state_dir,
            runtime_dir,
            socket_path,
        })
    }

    /// Creates an isolated `RuntimePaths` rooted inside `base_dir` (ideal for tests).
    #[must_use]
    pub fn from_dir(base_dir: &Path) -> Self {
        Self {
            state_dir: base_dir.to_path_buf(),
            runtime_dir: base_dir.to_path_buf(),
            socket_path: base_dir.join("daemon.sock"),
            db_path: base_dir.join("sema.db"),
            log_path: base_dir.join("daemon.log"),
            pid_path: base_dir.join("daemon.pid"),
            lock_path: base_dir.join("daemon.lock"),
        }
    }

    /// Ensures state and runtime directories exist with restrictive `0700` permissions on Unix.
    pub fn ensure_dirs(&self) -> Result<()> {
        create_private_dir(&self.state_dir)?;
        create_private_dir(&self.runtime_dir)?;
        if let Some(parent) = self.socket_path.parent() {
            create_private_dir(parent)?;
        }
        Ok(())
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Canonicalizes a workspace path and walks upward to find the Git root if inside a repository.
///
/// If `path` is a file, starts from its parent directory. If `path` does not exist on disk yet,
/// falls back to normalizing the path lexically after validating it is non-empty.
pub fn canonicalize_workspace_root(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(SemaError::InvalidPath {
            path: String::new(),
            reason: "workspace path cannot be empty".to_string(),
        });
    }

    let resolved = if path.exists() {
        let canonical = std::fs::canonicalize(path)?;
        if canonical.is_file() {
            canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(canonical)
        } else {
            canonical
        }
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Walk up looking for `.git` (directory or gitfile for worktrees).
    let mut cursor = Some(resolved.as_path());
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            return Ok(dir.to_path_buf());
        }
        cursor = dir.parent();
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_git_root_from_nested_subdir() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(tmp.path())?;
        std::fs::create_dir(root.join(".git"))?;
        let nested = root.join("crates").join("sema-core");
        std::fs::create_dir_all(&nested)?;

        let detected = canonicalize_workspace_root(&nested)?;
        assert_eq!(detected, root);
        Ok(())
    }

    #[test]
    fn from_dir_sets_all_paths_under_base() {
        let base = Path::new("/tmp/sema-test-123");
        let paths = RuntimePaths::from_dir(base);
        assert_eq!(paths.socket_path, base.join("daemon.sock"));
        assert_eq!(paths.db_path, base.join("sema.db"));
        assert_eq!(paths.pid_path, base.join("daemon.pid"));
    }
}
