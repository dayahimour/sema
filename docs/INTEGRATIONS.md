# Sema — Agent Integrations, Auto-Setup & Enforcement Hooks

A core strength of Sema is **zero-friction adoption** across all major GUI and CLI AI coding tools.

Running `sema init` inside any project automatically detects installed agents on the developer's machine and configures them safely (never overwriting existing user configs — always merging cleanly and creating backups).

---

## 1. Integration Matrix

| Agent / IDE | MCP Support | Rules / Instructions File | Enforcement Hooks | Integration Strategy |
|---|---|---|---|---|
| **Antigravity** | Yes (`mcp_config.json`) | `AGENTS.md` / `.agents/` | Hooks & MCP | Register `sema mcp` + workspace instructions |
| **Claude Code** | Yes (`.mcp.json` / `~/.claude.json`) | `CLAUDE.md` | **Yes (`PreToolUse` / `PostToolUse`)** | MCP + Hard hooks blocking unleased edits & parallel builds |
| **Cursor** | Yes (`.cursor/mcp.json`) | `.cursor/rules/sema.mdc` | Hooks (where supported) | MCP + Cursor rule file |
| **OpenAI Codex** | Yes (`~/.codex/config.toml`) | `AGENTS.md` | CLI wrapper / rules | MCP + `AGENTS.md` |
| **OpenCode** | Yes (`opencode.json`) | `AGENTS.md` | Plugin / tool hooks | MCP + hooks |
| **Windsurf** | Yes (`mcp_config.json`) | `.windsurfrules` | Rules + MCP | MCP + rules |
| **Cline / Roo Code** | Yes (MCP settings JSON) | `.clinerules` / `.roorules` | Rules + MCP | MCP + rules |
| **Devin / Generic CLI** | MCP / CLI | `AGENTS.md` | `sema run` wrapper | MCP or direct `sema` CLI commands |

---

## 2. Hard Enforcement via `sema hook`

Prompt instructions alone are ~85–95% reliable because LLMs can occasionally forget to check locks or run a build impulsively. For agents that support tool hooks (such as Claude Code and OpenCode), `sema` provides ultra-fast (<5ms) native Rust hook handlers:

### 2.1 Pre-Edit Hook (`sema hook pre-edit`)
Triggered before `Edit` / `Write` / `MultiEdit` tools:
1. Reads target file path from hook stdin JSON.
2. Queries `sema-daemon` over Unix socket: *"Is this file exclusively leased by another agent?"*
3. **If leased by a peer:** Exits with block code and prints a clear structured message to the agent:
   > `[sema] BLOCKED: src/auth.rs is currently leased by antigravity#1 ("Refactoring JWT verification", expires in 210s). Wait or work on another file.`
4. **If free:** Automatically acquires/refreshes a short lease for the calling agent (optional auto-claim mode) and allows the edit!

### 2.2 Pre-Shell Hook (`sema hook pre-exec`)
Triggered before shell/bash execution:
1. Inspects the command string against `heavy_command_patterns` (e.g., `cargo build`, `npm run build`, `pytest`, `docker build`).
2. Checks `sema-daemon` for active heavy slots and live CPU/RAM pressure.
3. **If system is overloaded or another heavy build is running:**
   - Either blocks with a clear reason (`[sema] DEFERRED: Heavy build already running by cursor#1 (cargo test). CPU: 88%. Wait or ask sema to queue.`), OR
   - Suggests / wraps execution via `sema run -- <command>` so it waits safely in the FIFO queue instead of crashing the machine.

### 2.3 Post-Edit Hook (`sema hook post-edit`)
Triggered after file modification:
- Logs the touched path into `activity_log` automatically so peers have real-time visibility even if the agent forgot to call `log_note`.

---

## 3. Managed Rule Snippet (Injected by `sema init`)

`sema init` injects a clearly delimited block (`<!-- sema:start -->` ... `<!-- sema:end -->`) into `AGENTS.md` (and tool-specific rule files if requested) so updates are idempotent:

```markdown
<!-- sema:start -->
## Multi-Agent Coordination (Sema)
This repository uses **Sema** to coordinate multiple AI agents working in parallel and protect system resources.
1. Call `workspace_status` before starting work to see active agents, leased files, running builds, and open handoffs.
2. Call `claim_files` before editing files, and never modify files leased by another agent.
3. Call `release_files` with a brief summary when you finish editing a group of files.
4. Before running heavy builds, test suites, or Docker commands, call `acquire_job_slot` (or run via `sema run -- <cmd>`) so parallel builds do not overload CPU/RAM.
5. Check `active_services` before starting a dev server to avoid port conflicts.
6. When stopping mid-task or handing off to another tool, call `create_handoff`.
<!-- sema:end -->
```

---

## 4. Optional Isolation Mode: Git Worktrees (Phase 4)

When two agents genuinely need to perform large, overlapping refactors simultaneously (e.g., both touching `Cargo.toml` or shared core modules):
- `sema worktree create <task-name>` creates a lightweight sibling Git worktree and registers it with the daemon.
- File leases are scoped per-worktree (so agents don't block each other's edits), while **Resource Guard (CPU/RAM/Build Semaphore)** and **Activity Feed** remain shared across the whole machine so two worktrees still don't melt the CPU with parallel builds!
- `sema worktree merge <task-name>` assists with clean integration back to the main branch.
