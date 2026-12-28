use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};

use crate::error::{Result, SemaError};
use crate::model::LeaseMode;

/// Normalizes a workspace-relative path or glob pattern.
///
/// Rules:
/// - Converts Windows backslashes (`\`) to forward slashes (`/`).
/// - Rejects absolute paths, null bytes, empty paths, and `..` traversal segments.
/// - Strips redundant `./` and repeated slashes.
/// - Validates glob syntax when wildcards (`*`, `?`, `[`, `{`) are present.
pub fn normalize_pattern(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SemaError::InvalidPath {
            path: raw.to_string(),
            reason: "path pattern cannot be empty".to_string(),
        });
    }
    if trimmed.contains('\0') {
        return Err(SemaError::InvalidPath {
            path: raw.to_string(),
            reason: "path pattern cannot contain null bytes".to_string(),
        });
    }

    let unified = trimmed.replace('\\', "/");

    if unified.starts_with('/') || has_windows_drive_prefix(&unified) {
        return Err(SemaError::InvalidPath {
            path: raw.to_string(),
            reason: "path pattern must be relative to the workspace root".to_string(),
        });
    }

    let mut segments = Vec::new();
    for segment in unified.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(SemaError::InvalidPath {
                    path: raw.to_string(),
                    reason: "path traversal ('..') is forbidden".to_string(),
                });
            }
            seg => segments.push(seg),
        }
    }

    if segments.is_empty() {
        return Err(SemaError::InvalidPath {
            path: raw.to_string(),
            reason: "path cannot resolve to workspace root; use '**' to claim all files"
                .to_string(),
        });
    }

    let normalized = segments.join("/");

    if is_glob(&normalized) {
        compile_glob(&normalized)?;
    }

    Ok(normalized)
}

/// Normalizes a path that may be either workspace-relative or an absolute path inside
/// `workspace_root`. Paths outside `workspace_root` are rejected.
pub fn normalize_workspace_relative(raw: &str, workspace_root: &Path) -> Result<String> {
    let trimmed = raw.trim();
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() {
        if let Ok(stripped) = candidate.strip_prefix(workspace_root) {
            let rel = stripped.to_string_lossy();
            return normalize_pattern(&rel);
        }
        return Err(SemaError::InvalidPath {
            path: raw.to_string(),
            reason: format!(
                "absolute path is outside workspace '{}'",
                workspace_root.display()
            ),
        });
    }
    normalize_pattern(trimmed)
}

/// Lightweight descriptor of a lease used for conflict checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseSpec<'a> {
    pub agent_id: &'a str,
    pub worktree_path: Option<&'a str>,
    pub mode: LeaseMode,
    pub pattern: &'a str,
}

/// Returns `true` if two lease specifications conflict.
///
/// Conflict semantics:
/// - Two `Shared` leases never conflict.
/// - Leases owned by the same `agent_id` never conflict with each other.
/// - Agents operating in different `worktree_path`s do NOT block each other's file leases.
/// - Otherwise, conflict occurs iff `patterns_overlap(a.pattern, b.pattern)` is `true`.
pub fn leases_conflict(a: &LeaseSpec<'_>, b: &LeaseSpec<'_>) -> Result<bool> {
    if a.agent_id == b.agent_id {
        return Ok(false);
    }
    if a.mode == LeaseMode::Shared && b.mode == LeaseMode::Shared {
        return Ok(false);
    }
    if a.worktree_path != b.worktree_path {
        return Ok(false);
    }
    patterns_overlap(a.pattern, b.pattern)
}

/// Determines whether two normalized (or raw) path/glob patterns can refer to any common file.
pub fn patterns_overlap(raw_a: &str, raw_b: &str) -> Result<bool> {
    let a = normalize_pattern(raw_a)?;
    let b = normalize_pattern(raw_b)?;

    if a == b {
        return Ok(true);
    }

    let glob_a = is_glob(&a);
    let glob_b = is_glob(&b);

    match (glob_a, glob_b) {
        (false, false) => Ok(is_path_prefix(&a, &b) || is_path_prefix(&b, &a)),
        (false, true) => concrete_overlaps_glob(&a, &b),
        (true, false) => concrete_overlaps_glob(&b, &a),
        (true, true) => globs_overlap(&a, &b),
    }
}

fn concrete_overlaps_glob(concrete: &str, glob: &str) -> Result<bool> {
    let matcher = compile_glob(glob)?;

    // 1. Direct match: glob matches the concrete path itself.
    if matcher.is_match(concrete) {
        return Ok(true);
    }

    // 2. Glob matches an ancestor directory of `concrete` (e.g., `src/*` vs `src/auth/jwt.rs`).
    let mut prefix = concrete;
    while let Some((parent, _)) = prefix.rsplit_once('/') {
        if matcher.is_match(parent) {
            return Ok(true);
        }
        prefix = parent;
    }

    // 3. `concrete` is a directory containing the glob's static prefix
    //    (e.g., `src/auth` vs `src/auth/*.rs` or `src` vs `src/auth/jwt.*`).
    let static_prefix = static_dir_prefix(glob);
    if !static_prefix.is_empty() && is_path_prefix(concrete, static_prefix) {
        return Ok(true);
    }

    // 4. `concrete` is a directory and the glob matches children inside it
    //    (e.g., `src/auth` vs `src/auth/**` or `**/auth/**`).
    let probe = format!("{concrete}/__sema_probe__");
    Ok(matcher.is_match(&probe))
}

fn globs_overlap(a: &str, b: &str) -> Result<bool> {
    // 1. Disjoint static directory prefixes guarantee zero intersection
    //    (e.g., `src/auth/**` vs `src/billing/**`).
    let prefix_a = static_dir_prefix(a);
    let prefix_b = static_dir_prefix(b);
    if !prefix_a.is_empty()
        && !prefix_b.is_empty()
        && !is_path_prefix(prefix_a, prefix_b)
        && !is_path_prefix(prefix_b, prefix_a)
    {
        return Ok(false);
    }

    // 2. If both globs constrain files to distinct literal extensions
    //    (e.g., `src/*.rs` vs `src/*.md` or `**/*.rs` vs `**/*.toml`), they cannot overlap.
    if let (Some(ext_a), Some(ext_b)) = (literal_extension(a), literal_extension(b))
        && ext_a != ext_b
    {
        return Ok(false);
    }

    // 3. Single-segment depth mismatch when neither uses `**`
    //    (e.g., `src/*.rs` has depth 2, `src/auth/*.rs` has depth 3 -> disjoint).
    if !a.contains("**") && !b.contains("**") {
        let segs_a: Vec<&str> = a.split('/').collect();
        let segs_b: Vec<&str> = b.split('/').collect();
        let min_len = segs_a.len().min(segs_b.len());
        for i in 0..min_len {
            let sa = segs_a[i];
            let sb = segs_b[i];
            if !is_glob(sa) && !is_glob(sb) && sa != sb {
                return Ok(false);
            }
        }
        // If depths differ and the shorter pattern has a concrete extension or wildcard that
        // cannot match the deeper segment (e.g., `src/*.rs` vs `src/auth/*.rs`), check whether
        // the shorter pattern could match the directory prefix at its last segment.
        if segs_a.len() != segs_b.len() {
            let (shorter, longer_segs) = if segs_a.len() < segs_b.len() {
                (a, &segs_b)
            } else {
                (b, &segs_a)
            };
            let shorter_matcher = compile_glob(shorter)?;
            let prefix_len = segs_a.len().min(segs_b.len());
            let prefix_segs = &longer_segs[..prefix_len];
            // Only if every prefix segment of the longer pattern is concrete can we safely rule out
            // a match against the shorter pattern.
            if prefix_segs.iter().all(|s| !is_glob(s)) {
                let candidate_dir = prefix_segs.join("/");
                if !shorter_matcher.is_match(&candidate_dir) {
                    return Ok(false);
                }
            }
        }
    }

    // Conservative fallback: when two globs could plausibly intersect, treat as overlapping.
    Ok(true)
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher> {
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| SemaError::InvalidPath {
            path: pattern.to_string(),
            reason: format!("invalid glob pattern: {err}"),
        })?;
    Ok(glob.compile_matcher())
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Returns `true` if `parent` equals `child` or is an ancestor directory of `child` on a `/` boundary.
fn is_path_prefix(parent: &str, child: &str) -> bool {
    child == parent
        || child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Extracts the longest leading sequence of non-glob path segments.
fn static_dir_prefix(pattern: &str) -> &str {
    let mut end = 0usize;
    for (idx, part) in pattern.split('/').enumerate() {
        if is_glob(part) {
            break;
        }
        if idx > 0 {
            end += 1; // slash
        }
        end += part.len();
    }
    &pattern[..end]
}

/// Returns a literal extension (e.g., `".rs"`) if the final path segment ends with a
/// non-glob `.ext` suffix and is not a recursive `**` wildcard.
fn literal_extension(pattern: &str) -> Option<&str> {
    let last_seg = pattern.rsplit('/').next()?;
    if last_seg == "**" || last_seg.ends_with('*') || last_seg.ends_with('?') {
        return None;
    }
    let dot_pos = last_seg.rfind('.')?;
    let ext = &last_seg[dot_pos..];
    if ext.len() > 1 && !is_glob(ext) {
        Some(ext)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_slashes_and_dot_segments() -> Result<()> {
        assert_eq!(normalize_pattern("./src/auth//jwt.rs")?, "src/auth/jwt.rs");
        assert_eq!(normalize_pattern(r"src\auth\mod.rs")?, "src/auth/mod.rs");
        assert_eq!(normalize_pattern("src/auth/")?, "src/auth");
        Ok(())
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert!(normalize_pattern("../secret.txt").is_err());
        assert!(normalize_pattern("src/../../etc/passwd").is_err());
        assert!(normalize_pattern("/etc/passwd").is_err());
        assert!(normalize_pattern("").is_err());
        assert!(normalize_pattern("./").is_err());
        assert!(normalize_pattern("C:\\Users\\foo").is_err());
        assert!(normalize_pattern("src/[unclosed").is_err());
    }

    #[test]
    fn strips_workspace_root_when_absolute_inside_workspace() -> Result<()> {
        let root = Path::new("/home/dev/sema");
        assert_eq!(
            normalize_workspace_relative("/home/dev/sema/src/main.rs", root)?,
            "src/main.rs"
        );
        assert!(normalize_workspace_relative("/etc/passwd", root).is_err());
        Ok(())
    }

    #[test]
    fn detects_exact_and_directory_containment_without_prefix_trap() -> Result<()> {
        assert!(patterns_overlap("src/auth.rs", "src/auth.rs")?);
        assert!(patterns_overlap("src/auth/", "src/auth/jwt.rs")?);
        assert!(patterns_overlap("src/auth/jwt.rs", "src/auth")?);
        assert!(patterns_overlap("src", "src/auth/sub/jwt.rs")?);
        // Segment boundary guard: `src/auth` must NOT overlap `src/auth_v2/jwt.rs`!
        assert!(!patterns_overlap("src/auth", "src/auth_v2/jwt.rs")?);
        assert!(!patterns_overlap("src/auth.rs", "src/billing.rs")?);
        Ok(())
    }

    #[test]
    fn detects_glob_and_concrete_overlaps() -> Result<()> {
        assert!(patterns_overlap("src/auth/**", "src/auth/jwt.rs")?);
        assert!(patterns_overlap("src/auth/**", "src/auth/deep/mod.rs")?);
        assert!(patterns_overlap("src/auth/**", "src/auth")?);
        assert!(patterns_overlap("src/*.rs", "src/main.rs")?);
        assert!(!patterns_overlap("src/*.rs", "src/auth/jwt.rs")?);
        assert!(!patterns_overlap("src/*.rs", "src/README.md")?);
        assert!(patterns_overlap(
            "**/Cargo.toml",
            "crates/sema-core/Cargo.toml"
        )?);
        assert!(!patterns_overlap(
            "**/Cargo.toml",
            "crates/sema-core/src/lib.rs"
        )?);
        Ok(())
    }

    #[test]
    fn detects_glob_vs_glob_overlaps_and_disjoint_sets() -> Result<()> {
        assert!(patterns_overlap("src/**", "src/auth/**")?);
        assert!(patterns_overlap("src/auth/*.rs", "src/auth/jwt.*")?);
        assert!(patterns_overlap("**/*.rs", "src/auth/**")?);
        assert!(!patterns_overlap("src/auth/**", "src/billing/**")?);
        assert!(!patterns_overlap("src/*.rs", "src/*.md")?);
        assert!(!patterns_overlap("**/*.rs", "**/*.toml")?);
        assert!(!patterns_overlap("src/*.rs", "src/auth/*.rs")?);
        Ok(())
    }

    #[test]
    fn respects_lease_mode_same_agent_and_worktree_scoping() -> Result<()> {
        // Same agent renewing own lease -> no conflict.
        assert!(!leases_conflict(
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: None,
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: None,
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
        )?);

        // Two shared leases -> no conflict.
        assert!(!leases_conflict(
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: None,
                mode: LeaseMode::Shared,
                pattern: "src/auth.rs",
            },
            &LeaseSpec {
                agent_id: "a2",
                worktree_path: None,
                mode: LeaseMode::Shared,
                pattern: "src/auth.rs",
            },
        )?);

        // Exclusive vs shared -> conflict!
        assert!(leases_conflict(
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: None,
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
            &LeaseSpec {
                agent_id: "a2",
                worktree_path: None,
                mode: LeaseMode::Shared,
                pattern: "src/auth.rs",
            },
        )?);

        // Different git worktrees -> no conflict!
        assert!(!leases_conflict(
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: Some("/repo-wt-a"),
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
            &LeaseSpec {
                agent_id: "a2",
                worktree_path: Some("/repo-wt-b"),
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
        )?);

        // Same git worktree -> conflict!
        assert!(leases_conflict(
            &LeaseSpec {
                agent_id: "a1",
                worktree_path: Some("/repo-wt-a"),
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
            &LeaseSpec {
                agent_id: "a2",
                worktree_path: Some("/repo-wt-a"),
                mode: LeaseMode::Exclusive,
                pattern: "src/auth.rs",
            },
        )?);
        Ok(())
    }
}
