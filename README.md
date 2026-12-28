# Sema

**Local Multi-Agent Coordinator, Resource Guard, and Handoff Engine — written in Pure Rust.**

> *Semaphore for AI Coding Agents.*

Modern developers routinely run multiple AI coding agents on the same repository at the same time — **Antigravity, Claude Code, Cursor, Codex, OpenCode, Windsurf, Devin, Cline**, and others — across both GUI apps and terminals, driven by separate subscriptions, rate limits, and model strengths.

Without a local control plane, parallel agents collide:
- **Code clobbering:** Agent A overwrites or deletes edits made by Agent B, or both collide on `.git/index.lock`.
- **Machine freezes & reboots:** Both agents launch heavy builds, test suites, Docker builds, or dev servers simultaneously, saturating CPU/RAM and triggering OOM crashes.
- **Painful context switching:** Hitting a usage quota on one agent forces you to manually re-explain the entire task state to another agent.

**Sema** solves all three with a single, ultra-lightweight **Pure Rust** binary.

---

## Core Capabilities

1. **Shared Awareness & File Leases (`claim` / `release`)**
   - Every connected agent registers with the local `sema` daemon and claims files/directories with a declared intent and TTL heartbeat.
   - Prevents silent overwrites, logs every completed change to a shared activity feed, and automatically expires locks if an agent crashes or closes.
   - Backed by a real-time filesystem watcher and optional Pre-Tool hooks for hard enforcement.

2. **Resource Guard & Heavy-Job Queue (CPU / RAM / Build Semaphore)**
   - Monitors live CPU, RAM, load average, active heavy commands, and bound localhost ports.
   - Coordinates builds, compilers, test runners, and background daemons (`cargo build`, `npm run build`, `pytest`, `docker`, dev servers) through a fair local semaphore queue so parallel agents never overload or crash your machine.

3. **Zero-Friction Agent Handoff (`handoff` / `pickup`)**
   - Captures a structured, self-contained task snapshot (goal, git branch/diff summary, modified files, completed items, remaining steps, blockers, test status).
   - Switch from Claude Code to Antigravity, Cursor, or Codex in seconds without losing momentum.

4. **Universal Integration via MCP + CLI + Hooks**
   - Works across heterogeneous GUI and CLI agents through one local **Model Context Protocol (MCP)** server.
   - `sema init` automatically configures MCP entries, agent instruction snippets (`AGENTS.md`, `CLAUDE.md`, `.cursorrules`), and supported enforcement hooks.

---

## Architecture at a Glance

```text
+------------------+  +------------------+  +------------------+
|   Antigravity    |  |   Claude Code    |  |  Cursor / Codex  |
|   (GUI / MCP)    |  |   (CLI / Hooks)  |  |  OpenCode / etc. |
+--------+---------+  +--------+---------+  +--------+---------+
         |                     |                     |
         +---------------------+---------------------+
                               |  MCP (stdio / HTTP) & Hooks
                               v
                   +-----------------------+
                   |    sema-mcp / CLI     |
                   +-----------+-----------+
                               |  Unix Domain Socket / Local IPC
                               v
             +-----------------------------------+
             |         sema-daemon (Rust)        |
             |-----------------------------------|
             | - SQLite State Store (WAL)        |
             | - Lease & Heartbeat Manager       |
             | - Resource & Build Queue Guard    |
             | - FS Watcher & Port Tracker       |
             | - Handoff Snapshot Engine         |
             | - Local Dashboard (HTTP / TUI)    |
             +-----------------------------------+
```

---

## Quick Start (One Command!)

### 1. Install `sema` (Pure Rust)
```bash
cargo install --git https://github.com/dayahimour/sema sema-cli
# or locally from a clone:
cargo install --path crates/sema-cli
```

### 2. Connect ALL Your AI Agents Automatically
```bash
sema setup
```
`sema setup` automatically detects your installed tools (**Antigravity, Claude Code, OpenAI Codex, Cursor, OpenCode, Windsurf**), registers `sema mcp` globally (with `.sema.bak` backups), wires enforcement hooks, initializes the current repository's rules, and starts `sema-daemon` in one step!

> **Using an AI agent to install Sema?** Just tell Antigravity, Claude Code, Cursor, or Codex:
> *"Install `sema` from https://github.com/dayahimour/sema and run `sema setup`."*

### Daily Commands
```bash
# Live workspace status (agents, leases, CPU/RAM, heavy jobs, ports, handoffs)
sema status

# Launch embedded graphical Web Dashboard strictly on http://127.0.0.1:7742
sema ui

# Launch interactive Ratatui live terminal dashboard
sema top

# Run heavy builds/tests safely through the FIFO Resource Guard semaphore
sema run -- cargo test --workspace

# Inspect or force-unlock active file leases
sema lease list
sema lease unlock --all

# Create, view, or copy standardized cross-agent handoffs
sema handoff create --title "Finish auth" --goal "Complete JWT refresh" --resume-prompt "Continue in src/auth.rs"
sema handoff list
sema handoff copy

# Optional isolated Git worktrees (isolated file leases, shared Resource Guard)
sema worktree create auth-refactor
sema worktree list
sema worktree merge auth-refactor --delete
```

---

## Project Documentation

Read these documents in order before writing code:

1. [AGENTS.md](./AGENTS.md) — Rules and workflow for any AI agent contributing to this repository.
2. [docs/VISION.md](./docs/VISION.md) — Product vision, user pain points, design principles, and non-goals.
3. [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) — Pure Rust crate architecture, IPC, SQLite schema, lease engine, and resource guard.
4. [docs/MCP_SPEC.md](./docs/MCP_SPEC.md) — Exact MCP tools, resources, schemas, and conflict-handling contracts.
5. [docs/INTEGRATIONS.md](./docs/INTEGRATIONS.md) — Auto-configuration, agent adapters, enforcement hooks, and optional Git Worktree mode.
6. [docs/ROADMAP.md](./docs/ROADMAP.md) — Phased implementation plan from Phase 0 scaffold to v1.0.

---

## Engineering Philosophy

- **Pure Rust, Single Binary:** Minimal memory footprint (< 15 MB RSS for the daemon). A tool designed to protect system resources must never waste them.
- **Local-First & Private:** Zero cloud dependencies, zero telemetry, Unix sockets (`0600`) or `127.0.0.1` only.
- **Crash-Safe by Design:** Every lock is a time-bounded lease with heartbeats; dead agents never brick a workspace.
- **Defense in Depth:** Combine cooperative MCP awareness, rule files, filesystem watching, and hard pre-tool hooks where supported.

---

## License

Dual-licensed under `MIT OR Apache-2.0`.
