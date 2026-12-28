//! Auto-configuration adapters (`sema init`) and hook stdin payload parsing for
//! Antigravity, Claude Code, Cursor, Codex, OpenCode, and Windsurf.

use std::path::{Path, PathBuf};

use sema_core::{Result, SemaError};
use serde_json::{Map, Value, json};

pub const MARKER_START: &str = "<!-- sema:start -->";
pub const MARKER_END: &str = "<!-- sema:end -->";

/// Supported AI coding clients targeted by `sema init`.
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

/// Options controlling what `sema init` generates/merges inside a repository.
#[derive(Debug, Clone)]
pub struct InitOptions {
    pub clients: Vec<ClientKind>,
    pub install_hooks: bool,
    pub create_backups: bool,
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
        }
    }
}

/// Summary of files created, updated, backed up, or unchanged by `sema init`.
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

/// Detects installed AI clients on the local machine by checking common config directories / PATH.
#[must_use]
pub fn detect_installed_clients() -> Vec<ClientKind> {
    let mut detected = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    if let Some(h) = &home {
        if h.join(".gemini").join("antigravity").exists() {
            detected.push(ClientKind::Antigravity);
        }
        if h.join(".claude").exists() || h.join(".claude.json").exists() {
            detected.push(ClientKind::ClaudeCode);
        }
        if h.join(".cursor").exists() {
            detected.push(ClientKind::Cursor);
        }
        if h.join(".codex").exists() {
            detected.push(ClientKind::Codex);
        }
        if h.join(".config").join("opencode").exists() {
            detected.push(ClientKind::OpenCode);
        }
        if h.join(".codeium").join("windsurf").exists() {
            detected.push(ClientKind::Windsurf);
        }
    }

    if detected.is_empty() {
        InitOptions::default().clients
    } else {
        detected
    }
}

/// Safely and idempotently configures Sema in `workspace_root` without clobbering existing files.
pub fn init_workspace(workspace_root: &Path, opts: &InitOptions) -> Result<InitReport> {
    let mut report = InitReport::default();

    // 1. Create `.sema/config.toml` if missing.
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

    // 2. Always maintain `AGENTS.md` (universal standard across Antigravity, Codex, OpenCode, etc.).
    upsert_marked_file(
        &workspace_root.join("AGENTS.md"),
        &managed_rule_snippet(),
        None,
        opts.create_backups,
        &mut report,
    )?;

    // 3. Client-specific rules, MCP configs, and hooks.
    for &client in &opts.clients {
        match client {
            ClientKind::ClaudeCode => {
                upsert_marked_file(
                    &workspace_root.join("CLAUDE.md"),
                    &managed_rule_snippet(),
                    None,
                    opts.create_backups,
                    &mut report,
                )?;
                merge_mcp_json(
                    &workspace_root.join(".mcp.json"),
                    "mcpServers",
                    "claude-code",
                    opts.create_backups,
                    &mut report,
                )?;
                if opts.install_hooks {
                    merge_claude_hooks(
                        &workspace_root.join(".claude").join("settings.json"),
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
            ClientKind::Cursor => {
                let header = "---\ndescription: Sema multi-agent coordination rules\nalwaysApply: true\n---\n\n";
                upsert_marked_file(
                    &workspace_root
                        .join(".cursor")
                        .join("rules")
                        .join("sema.mdc"),
                    &managed_rule_snippet(),
                    Some(header),
                    opts.create_backups,
                    &mut report,
                )?;
                merge_mcp_json(
                    &workspace_root.join(".cursor").join("mcp.json"),
                    "mcpServers",
                    "cursor",
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::OpenCode => {
                merge_opencode_json(
                    &workspace_root.join("opencode.json"),
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::Windsurf => {
                upsert_marked_file(
                    &workspace_root.join(".windsurfrules"),
                    &managed_rule_snippet(),
                    None,
                    opts.create_backups,
                    &mut report,
                )?;
            }
            ClientKind::Antigravity | ClientKind::Codex => {
                // `AGENTS.md` already covers workspace instructions; project `.mcp.json` also acts
                // as a standard MCP config entry point when ClaudeCode wasn't already selected.
                if !opts.clients.contains(&ClientKind::ClaudeCode) {
                    merge_mcp_json(
                        &workspace_root.join(".mcp.json"),
                        "mcpServers",
                        client.as_str(),
                        opts.create_backups,
                        &mut report,
                    )?;
                }
            }
        }
    }

    Ok(report)
}

/// Inserts or replaces the `<!-- sema:start --> ... <!-- sema:end -->` block idempotently.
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

fn merge_mcp_json(
    path: &Path,
    root_key: &str,
    client_name: &str,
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

    let desired = json!({
        "command": "sema",
        "args": ["mcp", "--client", client_name]
    });

    if servers_obj.get("sema") == Some(&desired) {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    servers_obj.insert("sema".to_string(), desired);
    write_json_object(path, existed, &original_text, &doc, create_backups, report)
}

fn merge_opencode_json(path: &Path, create_backups: bool, report: &mut InitReport) -> Result<()> {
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
        "command": ["sema", "mcp", "--client", "opencode"],
        "enabled": true
    });

    if mcp_obj.get("sema") == Some(&desired) {
        report.unchanged.push(path.to_path_buf());
        return Ok(());
    }

    mcp_obj.insert("sema".to_string(), desired);
    write_json_object(path, existed, &original_text, &doc, create_backups, report)
}

fn merge_claude_hooks(path: &Path, create_backups: bool, report: &mut InitReport) -> Result<()> {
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

    let pre_edit = json!({
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [{ "type": "command", "command": "sema hook pre-edit" }]
    });
    let pre_exec = json!({
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": "sema hook pre-exec" }]
    });
    let post_edit = json!({
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [{ "type": "command", "command": "sema hook post-edit" }]
    });

    changed |= ensure_hook_entry(hooks_obj, "PreToolUse", "sema hook pre-edit", pre_edit)?;
    changed |= ensure_hook_entry(hooks_obj, "PreToolUse", "sema hook pre-exec", pre_exec)?;
    changed |= ensure_hook_entry(hooks_obj, "PostToolUse", "sema hook post-edit", post_edit)?;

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

        // Pre-seed user content in AGENTS.md and .mcp.json.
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

        let claude_settings: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join(".claude").join("settings.json"),
        )?)?;
        assert_eq!(
            claude_settings["hooks"]["PreToolUse"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            claude_settings["hooks"]["PostToolUse"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        // Second run must be 100% idempotent (zero changes, zero duplicate blocks or hooks).
        let r2 = init_workspace(root, &opts)?;
        assert!(r2.created.is_empty());
        assert!(r2.updated.is_empty());
        assert_eq!(std::fs::read_to_string(root.join("AGENTS.md"))?, agents_md);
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
