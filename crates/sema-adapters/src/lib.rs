//! Auto-configuration adapters (`sema init` / `sema setup`) and hook stdin payload parsing for
//! Antigravity, Claude Code, Cursor, Codex, OpenCode, and Windsurf.

use std::path::{Path, PathBuf};

use sema_core::{Result, SemaError};
use serde_json::{Map, Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value as toml_value};

pub const MARKER_START: &str = "<!-- sema:start -->";
pub const MARKER_END: &str = "<!-- sema:end -->";

/// Supported AI coding clients targeted by `sema setup` and `sema init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKind {
    Antigravity,
    ClaudeCode,
    Cursor,
    Codex,
    OpenCode,
    Windsurf,
}

impl ClientKind {
    /// All supported clients.
    #[must_use]
    pub fn all() -> Vec<Self> {
        vec![
            Self::Antigravity,
            Self::ClaudeCode,
            Self::Cursor,
            Self::Codex,
            Self::OpenCode,
            Self::Windsurf,
        ]
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Cursor => "cursor",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Windsurf => "windsurf",
        }
    }
}

/// Options controlling what `sema init` / `sema setup` generates or merges.
#[derive(Debug, Clone)]
pub struct InitOptions {
    pub clients: Vec<ClientKind>,
    pub install_hooks: bool,
    pub create_backups: bool,
    /// When `false` (default for `sema init`), client-specific project files (`CLAUDE.md`,
    /// `.mcp.json`, `.cursor/*`, `opencode.json`, `.windsurfrules`, `.claude/settings.json`)
    /// are ONLY merged if they (or their parent client directory) already exist in the repo.
    /// When `true` (`--scaffold-all` or explicit `--clients`), creates missing client files too.
    pub scaffold_missing_client_files: bool,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            clients: vec![
                ClientKind::Antigravity,
                ClientKind::ClaudeCode,
                ClientKind::Cursor,
                ClientKind::Codex,
                ClientKind::OpenCode,
            ],
            install_hooks: true,
            create_backups: true,
            scaffold_missing_client_files: false,
        }
    }
}

/// Summary of files created, updated, backed up, or unchanged.
#[derive(Debug, Clone, Default)]
pub struct InitReport {
    pub created: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    pub backups: Vec<PathBuf>,
}

/// Standardized managed rule block injected between `<!-- sema:start -->` and `<!-- sema:end -->`.
#[must_use]
pub fn managed_rule_snippet() -> String {
    format!(
        "{MARKER_START}\n\
## Multi-Agent Coordination (Sema)\n\
This repository uses **Sema** to coordinate multiple AI agents working in parallel and protect system resources.\n\
1. Call `workspace_status` before starting work to see active agents, leased files, running builds, and open handoffs.\n\
2. Call `claim_files` before editing files, and never modify files leased by another agent.\n\
3. Call `release_files` with a brief summary when you finish editing a group of files.\n\
4. Before running heavy builds, test suites, or Docker commands, call `acquire_job_slot` (or run via `sema run -- <cmd>`) so parallel builds do not overload CPU/RAM.\n\
5. Check `active_services` before starting a dev server to avoid port conflicts.\n\
6. When stopping mid-task or handing off to another tool, call `create_handoff`.\n\
{MARKER_END}"
    )
}

/// Default commented `.sema/config.toml` written on first `sema init`.
#[must_use]
pub fn default_config_toml() -> &'static str {
    r#"# Sema per-project coordination & resource guard policy

[leases]
default_ttl_secs = 300
max_ttl_secs = 3600
reaper_interval_secs = 5
agent_stale_secs = 600

[resources]
max_heavy_slots = 1
max_cpu_percent = 80.0
min_free_ram_mb = 1536
heavy_command_patterns = [
  "cargo build", "cargo test", "cargo check", "cargo clippy",
  "npm run build", "pnpm build", "yarn build", "next build", "vite build", "tsc",
  "flutter build", "gradle", "./gradlew", "mvn ",
  "pytest", "playwright", "docker build", "make"
]
"#
}

/// Detects installed AI clients on the local machine by inspecting both config directories
/// and installed CLI binaries.
#[must_use]
pub fn detect_installed_clients() -> Vec<ClientKind> {
    let mut detected = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    if let Some(h) = &home {
        if h.join(".gemini").join("antigravity").exists() {
            detected.push(ClientKind::Antigravity);
        }
        if h.join(".claude").exists()
            || h.join(".claude.json").exists()
            || binary_exists("claude", h)
        {
            detected.push(ClientKind::ClaudeCode);
        }
        if h.join(".cursor").exists() || binary_exists("cursor", h) {
            detected.push(ClientKind::Cursor);
        }
        if h.join(".codex").exists() || binary_exists("codex", h) {
            detected.push(ClientKind::Codex);
        }
        if h.join(".config").join("opencode").exists()
            || h.join(".opencode").join("bin").join("opencode").exists()
            || binary_exists("opencode", h)
        {
            detected.push(ClientKind::OpenCode);
        }
        if h.join(".codeium").join("windsurf").exists() || binary_exists("windsurf", h) {
            detected.push(ClientKind::Windsurf);
        }
    }

    if detected.is_empty() {
        InitOptions::default().clients
    } else {
        detected
    }
}

fn binary_exists(name: &str, home: &Path) -> bool {
    if home.join(".local").join("bin").join(name).exists() {
        return true;
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(name).exists() {
                return true;
            }
        }
    }
    false
}

/// Registers `sema mcp` (and Claude Code enforcement hooks) globally across all selected
/// user-level AI client configs under `home_dir` using the exact `sema_bin` path.
///
/// Safe & idempotent: preserves all existing servers, hooks, keys, and TOML comments,
/// creating `.sema.bak` backups before modifying existing files when `create_backups` is true.
pub fn init_global_clients(
    home_dir: &Path,
    sema_bin: &Path,
    opts: &InitOptions,
) -> Result<InitReport> {
    let mut report = InitReport::default();
    let bin_str = sema_bin.to_string_lossy().to_string();

    for &client in &opts.clients {
        match client {
            ClientKind::Antigravity => {
                merge_mcp_json_with_bin(
                    &home_dir
                        .join(".gemini")
                        .join("antigravity")
                        .join("mcp_config.json"),
                    "mcpServers",
                    &bin_str,
                    "antigravity",
                    false,
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::ClaudeCode => {
                merge_mcp_json_with_bin(
                    &home_dir.join(".claude.json"),
                    "mcpServers",
                    &bin_str,
                    "claude-code",
                    true,
                    opts.create_backups,
                    &mut report,
                )?;
                if opts.install_hooks {
                    merge_claude_hooks_with_bin(
                        &home_dir.join(".claude").join("settings.json"),
                        &bin_str,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::Cursor => {
                merge_mcp_json_with_bin(
                    &home_dir.join(".cursor").join("mcp.json"),
                    "mcpServers",
                    &bin_str,
                    "cursor",
                    false,
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::Codex => {
                merge_codex_toml(
                    &home_dir.join(".codex").join("config.toml"),
                    &bin_str,
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::OpenCode => {
                merge_opencode_json_with_bin(
                    &home_dir
                        .join(".config")
                        .join("opencode")
                        .join("opencode.json"),
                    &bin_str,
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::Windsurf => {
                merge_mcp_json_with_bin(
                    &home_dir
                        .join(".codeium")
                        .join("windsurf")
                        .join("mcp_config.json"),
                    "mcpServers",
                    &bin_str,
                    "windsurf",
                    false,
                    opts.create_backups,
                    &mut report,
                )?;
            }
        }
    }

    Ok(report)
}

/// Safely and idempotently configures Sema in a project `workspace_root` without clobbering existing files.
pub fn init_workspace(workspace_root: &Path, opts: &InitOptions) -> Result<InitReport> {
    init_workspace_with_bin(workspace_root, "sema", opts)
}

/// Variant of [`init_workspace`] specifying the command path (e.g. `"sema"` or absolute path).
pub fn init_workspace_with_bin(
    workspace_root: &Path,
    sema_cmd: &str,
    opts: &InitOptions,
) -> Result<InitReport> {
    let mut report = InitReport::default();

    // 1. Create `.sema/config.toml` if missing, and exclude `.sema/handoffs/` in `.git/info/exclude`.
    let cfg_path = workspace_root.join(".sema").join("config.toml");
    if cfg_path.exists() {
        report.unchanged.push(cfg_path);
    } else {
        if let Some(parent) = cfg_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&cfg_path, default_config_toml())?;
        report.created.push(cfg_path);
    }
    ensure_git_info_exclude(workspace_root);

    // 2. Always maintain `AGENTS.md` (universal standard across Antigravity, Codex, OpenCode, etc.).
    //    Match case-insensitively (e.g. existing `agents.md` on Linux) to avoid creating duplicates.
    let agents_md = find_existing_case_insensitive(workspace_root, "AGENTS.md")
        .unwrap_or_else(|| workspace_root.join("AGENTS.md"));
    upsert_marked_file(
        &agents_md,
        &managed_rule_snippet(),
        None,
        opts.create_backups,
        &mut report,
    )?;

    // 3. Client-specific project files:
    //    By default (`scaffold_missing_client_files == false`), ONLY touch files that already exist
    //    in the project (or whose client directory like `.cursor/` / `.claude/` already exists),
    //    avoiding cluttering `git status` when global MCP is already registered via `sema setup`.
    let scaffold = opts.scaffold_missing_client_files;
    for &client in &opts.clients {
        match client {
            ClientKind::ClaudeCode => {
                let existing_claude = find_existing_case_insensitive(workspace_root, "CLAUDE.md");
                if let Some(claude_md) = existing_claude {
                    upsert_marked_file(
                        &claude_md,
                        &managed_rule_snippet(),
                        None,
                        opts.create_backups,
                        &mut report,
                    )?;
                } else if scaffold {
                    upsert_marked_file(
                        &workspace_root.join("CLAUDE.md"),
                        &managed_rule_snippet(),
                        None,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
                let mcp_json = workspace_root.join(".mcp.json");
                if scaffold || mcp_json.exists() {
                    merge_mcp_json_with_bin(
                        &mcp_json,
                        "mcpServers",
                        sema_cmd,
                        "claude-code",
                        false,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
                let claude_settings = workspace_root.join(".claude").join("settings.json");
                if opts.install_hooks
                    && (scaffold
                        || claude_settings.exists()
                        || workspace_root.join(".claude").exists())
                {
                    merge_claude_hooks_with_bin(
                        &claude_settings,
                        sema_cmd,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::Cursor => {
                let cursor_dir = workspace_root.join(".cursor");
                let cursor_rule = cursor_dir.join("rules").join("sema.mdc");
                if scaffold || cursor_dir.exists() || cursor_rule.exists() {
                    let header = "---\ndescription: Sema multi-agent coordination rules\nalwaysApply: true\n---\n\n";
                    upsert_marked_file(
                        &cursor_rule,
                        &managed_rule_snippet(),
                        Some(header),
                        opts.create_backups,
                        &mut report,
                    )?;
                }
                let cursor_mcp = cursor_dir.join("mcp.json");
                if scaffold || cursor_mcp.exists() {
                    merge_mcp_json_with_bin(
                        &cursor_mcp,
                        "mcpServers",
                        sema_cmd,
                        "cursor",
                        false,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::OpenCode => {
                let opencode_json = workspace_root.join("opencode.json");
                if scaffold || opencode_json.exists() {
                    merge_opencode_json_with_bin(
                        &opencode_json,
                        sema_cmd,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::Windsurf => {
                let windsurf_rules = workspace_root.join(".windsurfrules");
                if scaffold || windsurf_rules.exists() {
                    upsert_marked_file(
                        &windsurf_rules,
                        &managed_rule_snippet(),
                        None,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::Antigravity | ClientKind::Codex => {
                let mcp_json = workspace_root.join(".mcp.json");
                if !opts.clients.contains(&ClientKind::ClaudeCode)
                    && (scaffold || mcp_json.exists())
                {
                    merge_mcp_json_with_bin(
                        &mcp_json,
                        "mcpServers",
                        sema_cmd,
                        client.as_str(),
                        false,
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
        }
    }

    Ok(report)
}

/// Finds an existing file in `dir` matching `target_name` case-insensitively (e.g. `agents.md` vs `AGENTS.md`).
fn find_existing_case_insensitive(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let exact = dir.join(target_name);
    if exact.exists() {
        return Some(exact);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().eq_ignore_ascii_case(target_name) && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

/// Best-effort local Git exclusion of `.sema/handoffs/` in `.git/info/exclude`
/// (keeps `.gitignore` untouched while preventing runtime handoffs from dirtying `git status`).
fn ensure_git_info_exclude(workspace_root: &Path) {
    let exclude_path = workspace_root.join(".git").join("info").join("exclude");
    if !exclude_path.exists() {
        return;
    }
    let Ok(existing) = std::fs::read_to_string(&exclude_path) else {
        return;
    };
    if existing.lines().any(|l| l.trim() == ".sema/handoffs/") {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str("# Sema runtime handoffs\n.sema/handoffs/\n");
    let _ = std::fs::write(&exclude_path, updated);
}

/// Inserts or replaces the `<!-- sema:start --> ... <!-- sema:end -->` block idempotently.
#[must_use]
pub fn upsert_marked_block(existing: &str, block: &str) -> String {
    if let (Some(start), Some(end_marker)) =
        (existing.find(MARKER_START), existing.find(MARKER_END))
        && start <= end_marker
    {
        let end = end_marker + MARKER_END.len();
        let mut out = String::with_capacity(existing.len() + block.len());
        out.push_str(&existing[..start]);
        out.push_str(block);
        out.push_str(&existing[end..]);
        return out;
    }

    if existing.trim().is_empty() {
        format!("{block}\n")
    } else if existing.ends_with('\n') {
        format!("{existing}\n{block}\n")
    } else {
        format!("{existing}\n\n{block}\n")
    }
}

fn upsert_marked_file(
    path: &Path,
    block: &str,
    new_file_prefix: Option<&str>,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let original = std::fs::read_to_string(path)?;
        let updated = upsert_marked_block(&original, block);
        if updated == original {
            report.unchanged.push(path.to_path_buf());
        } else {
            if create_backups {
                backup_file(path, report)?;
            }
            std::fs::write(path, updated)?;
            report.updated.push(path.to_path_buf());
        }
    } else {
        let mut content = String::new();
        if let Some(prefix) = new_file_prefix {
            content.push_str(prefix);
        }
        content.push_str(block);
        content.push('\n');
        std::fs::write(path, content)?;
        report.created.push(path.to_path_buf());
    }
    Ok(())
}

fn merge_mcp_json_with_bin(
    path: &Path,
    root_key: &str,
    sema_cmd: &str,
    client_name: &str,
    include_stdio_type: bool,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let (existed, original_text, mut doc) = load_json_object(path)?;
    let servers = doc
        .entry(root_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers.as_object_mut().ok_or_else(|| {
        SemaError::Config(format!(
            "expected '{root_key}' to be a JSON object in {}",
            path.display()
        ))
    })?;

    let desired = if include_stdio_type {
        json!({
            "type": "stdio",
            "command": sema_cmd,
            "args": ["mcp", "--client", client_name]
        })
    } else {
        json!({
            "command": sema_cmd,
            "args": ["mcp", "--client", client_name]
        })
    };

    if servers_obj.get("sema") == Some(&desired) {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    servers_obj.insert("sema".to_string(), desired);
    write_json_object(path, existed, &original_text, &doc, create_backups, report)
}

fn merge_opencode_json_with_bin(
    path: &Path,
    sema_cmd: &str,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let (existed, original_text, mut doc) = load_json_object(path)?;
    let mcp = doc
        .entry("mcp".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let mcp_obj = mcp.as_object_mut().ok_or_else(|| {
        SemaError::Config(format!(
            "expected 'mcp' to be a JSON object in {}",
            path.display()
        ))
    })?;

    let desired = json!({
        "type": "local",
        "command": [sema_cmd, "mcp", "--client", "opencode"],
        "enabled": true
    });

    if mcp_obj.get("sema") == Some(&desired) {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    mcp_obj.insert("sema".to_string(), desired);
    write_json_object(path, existed, &original_text, &doc, create_backups, report)
}

fn merge_codex_toml(
    path: &Path,
    sema_cmd: &str,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let (existed, original_text) = if path.exists() {
        (true, std::fs::read_to_string(path)?)
    } else {
        (false, String::new())
    };

    let mut doc: DocumentMut = original_text
        .parse()
        .map_err(|err| SemaError::Config(format!("invalid TOML in {}: {err}", path.display())))?;

    // Check if `[mcp_servers.sema]` already has exact desired values.
    let already_matches = doc
        .get("mcp_servers")
        .and_then(Item::as_table)
        .and_then(|t| t.get("sema"))
        .and_then(Item::as_table)
        .is_some_and(|sema_tbl| {
            let cmd_ok = sema_tbl
                .get("command")
                .and_then(Item::as_str)
                .is_some_and(|c| c == sema_cmd);
            let args_ok = sema_tbl
                .get("args")
                .and_then(Item::as_array)
                .is_some_and(|arr| {
                    let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                    items == ["mcp", "--client", "codex"]
                });
            cmd_ok && args_ok
        });

    if already_matches {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    if !doc.contains_key("mcp_servers") {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc.insert("mcp_servers", Item::Table(servers));
    }

    let servers_tbl = doc
        .get_mut("mcp_servers")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| {
            SemaError::Config(format!(
                "expected 'mcp_servers' to be a TOML table in {}",
                path.display()
            ))
        })?;

    let mut sema_tbl = Table::new();
    sema_tbl.insert("command", toml_value(sema_cmd));
    let mut args = Array::new();
    args.push("mcp");
    args.push("--client");
    args.push("codex");
    sema_tbl.insert("args", toml_value(args));
    servers_tbl.insert("sema", Item::Table(sema_tbl));

    let rendered = doc.to_string();
    if existed && create_backups && !original_text.trim().is_empty() {
        backup_file(path, report)?;
    }

    std::fs::write(path, rendered)?;
    if existed {
        report.updated.push(path.to_path_buf());
    } else {
        report.created.push(path.to_path_buf());
    }
    Ok(())
}

fn merge_claude_hooks_with_bin(
    path: &Path,
    sema_cmd: &str,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let (existed, original_text, mut doc) = load_json_object(path)?;
    let hooks = doc
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks.as_object_mut().ok_or_else(|| {
        SemaError::Config(format!(
            "expected 'hooks' to be a JSON object in {}",
            path.display()
        ))
    })?;

    let mut changed = false;

    let pre_edit_cmd = format!("{sema_cmd} hook pre-edit");
    let pre_exec_cmd = format!("{sema_cmd} hook pre-exec");
    let post_edit_cmd = format!("{sema_cmd} hook post-edit");

    let pre_edit = json!({
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [{ "type": "command", "command": pre_edit_cmd }]
    });
    let pre_exec = json!({
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": pre_exec_cmd }]
    });
    let post_edit = json!({
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [{ "type": "command", "command": post_edit_cmd }]
    });

    changed |= ensure_hook_entry(hooks_obj, "PreToolUse", "hook pre-edit", pre_edit)?;
    changed |= ensure_hook_entry(hooks_obj, "PreToolUse", "hook pre-exec", pre_exec)?;
    changed |= ensure_hook_entry(hooks_obj, "PostToolUse", "hook post-edit", post_edit)?;

    if !changed {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    write_json_object(path, existed, &original_text, &doc, create_backups, report)
}

fn ensure_hook_entry(
    hooks_obj: &mut Map<String, Value>,
    event_key: &str,
    command_needle: &str,
    entry: Value,
) -> Result<bool> {
    let list = hooks_obj
        .entry(event_key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = list.as_array_mut().ok_or_else(|| {
        SemaError::Config(format!("expected hooks.{event_key} to be a JSON array"))
    })?;

    let already_present = arr.iter().any(|item| {
        serde_json::to_string(item).is_ok_and(|serialized| serialized.contains(command_needle))
    });
    if already_present {
        return Ok(false);
    }
    arr.push(entry);
    Ok(true)
}

fn load_json_object(path: &Path) -> Result<(bool, String, Map<String, Value>)> {
    if !path.exists() {
        return Ok((false, String::new(), Map::new()));
    }
    let text = std::fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok((true, text, Map::new()));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|err| SemaError::Config(format!("invalid JSON in {}: {err}", path.display())))?;
    let obj = parsed.as_object().cloned().ok_or_else(|| {
        SemaError::Config(format!("expected root JSON object in {}", path.display()))
    })?;
    Ok((true, text, obj))
}

fn write_json_object(
    path: &Path,
    existed: bool,
    original_text: &str,
    doc: &Map<String, Value>,
    create_backups: bool,
    report: &mut InitReport,
) -> Result<()> {
    let mut rendered = serde_json::to_string_pretty(&Value::Object(doc.clone()))?;
    rendered.push('\n');

    if existed && rendered == original_text {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    if existed && create_backups && !original_text.trim().is_empty() {
        backup_file(path, report)?;
    }

    std::fs::write(path, rendered)?;
    if existed {
        report.updated.push(path.to_path_buf());
    } else {
        report.created.push(path.to_path_buf());
    }
    Ok(())
}

fn backup_file(path: &Path, report: &mut InitReport) -> Result<()> {
    let file_name = path
        .file_name()
        .map(|n| format!("{}.sema.bak", n.to_string_lossy()))
        .unwrap_or_else(|| "backup.sema.bak".to_string());
    let backup = path.with_file_name(file_name);
    std::fs::copy(path, &backup)?;
    report.backups.push(backup);
    Ok(())
}

/// Extracted fields from a host agent's pre/post-tool hook stdin JSON payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookInput {
    pub file_path: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub client_name: Option<String>,
}

/// Parses hook stdin JSON emitted by Claude Code, OpenCode, or generic hook runners.
#[must_use]
pub fn parse_hook_stdin(raw: &str) -> HookInput {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return HookInput::default();
    };

    let tool_input = val.get("tool_input").or_else(|| val.get("input"));

    let file_path = tool_input
        .and_then(|ti| {
            ti.get("file_path")
                .or_else(|| ti.get("path"))
                .or_else(|| ti.get("target_file"))
        })
        .or_else(|| val.get("file_path"))
        .or_else(|| val.get("path"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let command = tool_input
        .and_then(|ti| ti.get("command").or_else(|| ti.get("cmd")))
        .or_else(|| val.get("command"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let cwd = val
        .get("cwd")
        .or_else(|| val.get("workspace_path"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let client_name = val
        .get("client_name")
        .or_else(|| val.get("session_name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    HookInput {
        file_path,
        command,
        cwd,
        client_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_idempotent_and_preserves_existing_user_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        std::fs::write(
            root.join("AGENTS.md"),
            "# My Custom Agent Rules\n\nKeep code clean.\n",
        )?;
        std::fs::write(
            root.join(".mcp.json"),
            r#"{ "mcpServers": { "other": { "command": "other-mcp" } } }"#,
        )?;

        let opts = InitOptions {
            clients: vec![
                ClientKind::Antigravity,
                ClientKind::ClaudeCode,
                ClientKind::Cursor,
                ClientKind::OpenCode,
            ],
            install_hooks: true,
            create_backups: true,
            scaffold_missing_client_files: true,
        };

        let r1 = init_workspace(root, &opts)?;
        assert!(!r1.created.is_empty());
        assert!(!r1.updated.is_empty());
        assert!(!r1.backups.is_empty());

        let agents_md = std::fs::read_to_string(root.join("AGENTS.md"))?;
        assert!(agents_md.contains("# My Custom Agent Rules"));
        assert!(agents_md.contains(MARKER_START));
        assert!(agents_md.contains(MARKER_END));

        let mcp_json: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join(".mcp.json"))?)?;
        assert_eq!(mcp_json["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(mcp_json["mcpServers"]["sema"]["command"], "sema");

        let r2 = init_workspace(root, &opts)?;
        assert!(r2.created.is_empty());
        assert!(r2.updated.is_empty());
        assert_eq!(std::fs::read_to_string(root.join("AGENTS.md"))?, agents_md);
        Ok(())
    }

    #[test]
    fn global_setup_merges_all_six_clients_idempotently_and_preserves_codex_comments() -> Result<()>
    {
        let home_dir = tempfile::tempdir()?;
        let home = home_dir.path();
        let sema_bin = Path::new("/home/test/.cargo/bin/sema");

        // Pre-seed realistic existing user configs.
        std::fs::create_dir_all(home.join(".gemini/antigravity"))?;
        std::fs::write(
            home.join(".gemini/antigravity/mcp_config.json"),
            r#"{"mcpServers":{"firebase":{"command":"fb"}}}"#,
        )?;
        std::fs::write(home.join(".claude.json"), r#"{"userID":"abc"}"#)?;
        std::fs::create_dir_all(home.join(".codex"))?;
        std::fs::write(
            home.join(".codex/config.toml"),
            "# Keep this comment\n[mcp_servers.existing]\ncommand = \"node\"\n",
        )?;

        let opts = InitOptions {
            clients: ClientKind::all(),
            install_hooks: true,
            create_backups: true,
            scaffold_missing_client_files: false,
        };

        let r1 = init_global_clients(home, sema_bin, &opts)?;
        assert!(!r1.created.is_empty());
        assert!(!r1.updated.is_empty());

        // Antigravity preserved existing server + added sema with absolute path.
        let agy: Value = serde_json::from_str(&std::fs::read_to_string(
            home.join(".gemini/antigravity/mcp_config.json"),
        )?)?;
        assert_eq!(agy["mcpServers"]["firebase"]["command"], "fb");
        assert_eq!(
            agy["mcpServers"]["sema"]["command"],
            "/home/test/.cargo/bin/sema"
        );

        // Claude preserved userID + added stdio MCP + hooks.
        let claude: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json"))?)?;
        assert_eq!(claude["userID"], "abc");
        assert_eq!(
            claude["mcpServers"]["sema"]["command"],
            "/home/test/.cargo/bin/sema"
        );

        // Codex preserved comment + existing table + added [mcp_servers.sema].
        let codex_toml = std::fs::read_to_string(home.join(".codex/config.toml"))?;
        assert!(codex_toml.contains("# Keep this comment"));
        assert!(codex_toml.contains("[mcp_servers.existing]"));
        assert!(codex_toml.contains("[mcp_servers.sema]"));
        assert!(codex_toml.contains("/home/test/.cargo/bin/sema"));

        // Second run is 100% idempotent!
        let r2 = init_global_clients(home, sema_bin, &opts)?;
        assert!(r2.created.is_empty());
        assert!(r2.updated.is_empty());
        Ok(())
    }

    #[test]
    fn default_init_is_non_invasive_and_only_touches_existing_client_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        // Repo only has CLAUDE.md (no .cursor, no opencode.json, no .windsurfrules, no .mcp.json).
        std::fs::write(root.join("CLAUDE.md"), "# Existing Claude rules\n")?;

        let opts = InitOptions {
            clients: ClientKind::all(),
            install_hooks: true,
            create_backups: true,
            scaffold_missing_client_files: false,
        };

        let report = init_workspace(root, &opts)?;
        // Should create ONLY `.sema/config.toml` and `AGENTS.md`, and update ONLY `CLAUDE.md`.
        assert_eq!(report.created.len(), 2);
        assert_eq!(report.updated.len(), 1);
        assert!(root.join(".sema/config.toml").exists());
        assert!(root.join("AGENTS.md").exists());
        assert!(
            std::fs::read_to_string(root.join("CLAUDE.md"))?.contains("# Existing Claude rules")
        );
        assert!(std::fs::read_to_string(root.join("CLAUDE.md"))?.contains(MARKER_START));
        // Must NOT pollute repo with unrequested client files!
        assert!(!root.join(".mcp.json").exists());
        assert!(!root.join(".claude/settings.json").exists());
        assert!(!root.join(".cursor/mcp.json").exists());
        assert!(!root.join("opencode.json").exists());
        assert!(!root.join(".windsurfrules").exists());
        Ok(())
    }

    #[test]
    fn reuses_existing_lowercase_agents_md_without_creating_duplicate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        std::fs::write(root.join("agents.md"), "# Existing lowercase agents file\n")?;
        let opts = InitOptions {
            clients: ClientKind::all(),
            install_hooks: true,
            create_backups: false,
            scaffold_missing_client_files: false,
        };

        let report = init_workspace(root, &opts)?;
        assert_eq!(report.created.len(), 1); // Only `.sema/config.toml`
        assert_eq!(report.updated.len(), 1); // Updated `agents.md`
        assert!(!root.join("AGENTS.md").exists());
        let content = std::fs::read_to_string(root.join("agents.md"))?;
        assert!(content.contains("# Existing lowercase agents file"));
        assert!(content.contains(MARKER_START));
        Ok(())
    }

    #[test]
    fn parses_claude_code_hook_stdin_payloads() {
        let edit_json =
            r#"{"tool_name":"Edit","cwd":"/repo","tool_input":{"file_path":"src/auth.rs"}}"#;
        let parsed = parse_hook_stdin(edit_json);
        assert_eq!(parsed.file_path.as_deref(), Some("src/auth.rs"));
        assert_eq!(parsed.cwd.as_deref(), Some("/repo"));

        let bash_json = r#"{"tool_name":"Bash","tool_input":{"command":"cargo test --workspace"}}"#;
        let parsed_cmd = parse_hook_stdin(bash_json);
        assert_eq!(
            parsed_cmd.command.as_deref(),
            Some("cargo test --workspace")
        );
    }
}
