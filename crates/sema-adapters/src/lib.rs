//! Auto-configuration adapters for Antigravity, Claude Code, Cursor, Codex, OpenCode,
//! and pre/post-tool enforcement hooks (Phase 3).

/// Supported AI coding clients targeted by `sema init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    Antigravity,
    ClaudeCode,
    Cursor,
    Codex,
    OpenCode,
    Windsurf,
}
