# Sema — Product Vision & Problem Statement

## 1. The Problem

Software development with AI has shifted from using a single assistant to orchestrating **multiple heterogeneous AI coding agents simultaneously** on the same codebase:

- Developers hold multiple subscriptions or tools: **Antigravity, Claude Code, Codex, Cursor, OpenCode, Devin, Windsurf, Cline, Roo Code**, etc.
- Increasingly, developers interact via **GUI apps alongside terminals**, assigning Task A (e.g., backend API refactor) to one agent and Task B (e.g., frontend UI or tests) to another agent in the **exact same project directory at the same time**.
- Each agent operates completely blind to the others.

This creates **four severe, daily failure modes**:

### Failure Mode 1: Silent Code Clobbering & Edit Collisions
Agent A reads `src/auth.rs`, starts editing it, while Agent B modifies or deletes functions in the same file (or moves a module). Neither knows what the other touched, leading to broken builds, lost work, and corrupted `.git/index.lock` states.

### Failure Mode 2: Resource Exhaustion, Machine Freezes & Reboots
Agents aggressively execute heavy background and foreground commands: `cargo build`, `tsc`, `npm run build`, `flutter build`, `docker build`, Playwright/Jest/pytest suites, and local dev servers. When two or three agents trigger heavy builds simultaneously on a developer laptop, CPU hits 100%, RAM fills up, swap thrashes, and the OS either freezes or forces a reboot.

### Failure Mode 3: Background Process & Port Collisions
Agent A starts a dev server on port `3000` or runs a long background watcher. Agent B tries to start the same server, hits `EADDRINUSE`, kills a random process, or leaves orphan background processes consuming memory silently.

### Failure Mode 4: Painful Switching & Quota Handoff
Developers frequently switch between tools mid-task — because one tool hit its 5-hour rate limit, another model is better at debugging a specific error, or they want a second opinion. Today, switching means manually summarizing git diffs, goals, failed attempts, and remaining steps into a new chat window.

---

## 2. The Vision

**Sema** is the **open-source local control plane** for multi-agent software development — a fast, invisible, Pure Rust traffic controller that sits underneath all of your coding agents.

With Sema running:
1. **Every agent sees every other agent** — who is active, what task they own, which files they hold leases on, and what they recently changed.
2. **Files are protected before edits happen** — through cooperative MCP leases, real-time filesystem conflict detection, and hard pre-tool enforcement hooks.
3. **Your machine never melts down** — Sema acts as a local **Resource & Build Semaphore**, throttling/queuing heavy builds and tests when another heavy job is running or CPU/RAM thresholds are exceeded, and tracking active background processes and ports.
4. **Switching tools takes one step** — any agent can write a standardized **Handoff Snapshot**, and any other agent (Antigravity, Claude Code, Cursor, Codex, OpenCode, etc.) can pick up the exact context immediately.

---

## 3. Target Users

- **Individual developers & power users** running 2–5 AI coding tools simultaneously on a laptop or workstation.
- **Open-source & startup engineers** mixing GUI IDEs (Antigravity, Cursor, Windsurf) with CLI agents (Claude Code, Codex, OpenCode) on the same repo.
- **Resource-constrained workstation users** (8GB–32GB RAM laptops) who cannot afford parallel Rust/Node/Android/Docker builds crashing their machine.

---

## 4. Core Design Principles

1. **Vendor-Agnostic First:** Sema does not lock you into one AI provider, editor, or terminal multiplexer. It bridges GUI and CLI agents equally via standard protocols (MCP + Hooks + Rules).
2. **Crash-Safe Over Strict-Forever:** AI agents crash, freeze, or get closed by the user constantly. Therefore, Sema uses **expiring leases with heartbeats**, never permanent deadlocks.
3. **Zero Overhead:** Written in **Pure Rust** as a single native binary. Idle RAM < 15 MB, sub-millisecond IPC latency.
4. **Progressive Enforcement:**
   - *Level 1 (Cooperative):* MCP tools + auto-injected `AGENTS.md` / `CLAUDE.md` / `.cursorrules`.
   - *Level 2 (Observational):* Filesystem watcher & OS process monitor detect rogue edits or heavy processes even if an agent forgot to check in.
   - *Level 3 (Hard Enforcement):* Pre-tool hooks (where supported by the host agent) block writes to leased files and intercept heavy commands before execution.
   - *Level 4 (Optional Isolation):* Managed `git worktree` mode when parallel agents genuinely need to touch overlapping files independently.
5. **Human-in-Control:** The developer can inspect, override, force-release any lease, pause/kill queued builds, or trigger a handoff at any moment via CLI, TUI, or local Web UI.

---

## 5. Non-Goals (What Sema Intentionally Does NOT Do)

To stay focused, fast, and reliable, Sema will **not**:
- Act as an LLM wrapper, API proxy, or chat interface replacing Antigravity, Cursor, or Claude Code.
- Require cloud accounts, login, telemetry, or remote servers.
- Become a heavy Electron desktop app.
- Replace Git — it complements Git (and optionally coordinates Git worktrees and index locks).
