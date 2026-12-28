# Sema — Implementation Roadmap

Build iteratively. Each phase produces a working, testable, genuinely useful binary. Do not skip ahead to UI polish before the core concurrency and resource guard engines are rock-solid.

---

## Phase 0 — Workspace Scaffold & Foundation
**Goal:** Compilable Pure Rust workspace with logging, config loading, and CI checks.

- [x] Initialize Cargo workspace (`Cargo.toml`) and crates (`sema-core`, `sema-store`, `sema-guard`, `sema-watcher`, `sema-daemon`, `sema-mcp`, `sema-adapters`, `sema-cli`).
- [x] Define core domain structs (`Workspace`, `Agent`, `FileLease`, `ActivityEvent`, `HeavyJob`, `Handoff`, `ResourceSnapshot`) in `sema-core`.
- [x] Implement `.sema/config.toml` parser with sensible defaults.
- [x] Set up `tracing` logging (file + stderr; strictly zero pollution on stdout).
- [x] Verify `cargo build`, `cargo test`, `cargo clippy`, `cargo fmt`.

---

## Phase 1 — Core Daemon, SQLite Store & File Lease Engine (MVP Core)
**Goal:** Multiple agents can connect via MCP, see each other, claim/release files safely, and auto-recover from crashes.

- [x] Implement `sema-store`: SQLite schema initialization, WAL mode, migrations, transactional CRUD.
- [x] Implement path normalization & overlap conflict engine in `sema-core` (exact files, parent/child dirs, globs, worktree scoping).
- [x] Implement `sema-daemon`:
  - Unix Domain Socket IPC server (`0600` permissions) with JSON-RPC request/response framing.
  - Auto-spawn daemon when CLI/MCP client finds no running daemon (PID file + lockfile race-free startup).
  - Background lease reaper (every 5s): expires TTL leases + checks PID liveness.
- [x] Implement `sema-mcp` (stdio transport):
  - `register_agent`
  - `workspace_status`
  - `claim_files`
  - `release_files`
  - `log_note`
  - MCP Resources (`sema://workspace/status`, `sema://workspace/activity`).
- [x] Implement `sema status` and `sema lease list / unlock` CLI commands.
- [x] **Verification:** Integration tests simulating 2 concurrent MCP clients claiming overlapping vs non-overlapping paths, plus simulated crash & TTL expiration.

---

## Phase 2 — Resource Guard, Heavy-Job Queue & Filesystem Watcher
**Goal:** Prevent laptop freezes/reboots from parallel builds and detect rogue edits outside MCP.

- [x] Implement `sema-guard` using `sysinfo`:
  - Live CPU %, available RAM MB, swap %, load average sampler.
  - Heavy-job semaphore with FIFO wait queue, configurable `max_heavy_slots`, `max_cpu_percent`, and `min_free_ram_mb`.
  - Managed command runner (`sema run -- <cmd>`) with process group (`PGID`) management and clean cleanup on signal/exit.
  - Active service & localhost port registry (`register_service` / `stop_service`).
  - Untracked heavy process detector inside managed workspace directories.
- [x] Expose `acquire_job_slot`, `release_job_slot`, `register_service`, `stop_service` in `sema-mcp`.
- [x] Implement `sema-watcher` using `notify`:
  - Detect external edits to exclusively leased files.
  - Log `conflict` events and attach warnings to the lease owner's next response.
- [x] **Verification:** Stress test launching 3 concurrent heavy commands through `sema run` / MCP and proving only 1 runs at a time while others queue cleanly and respect memory/CPU ceilings.

---

## Phase 3 — Seamless Handoff Protocol, `sema init` & Hard Hooks
**Goal:** One-command project onboarding, zero-friction switching between tools, and hard enforcement where supported.

- [ ] Implement `create_handoff` and `pickup_handoff` in `sema-core`, `sema-daemon`, and `sema-mcp`.
- [ ] Auto-enrich handoffs with Git branch, HEAD commit, dirty files, recent activity, and active dev servers; mirror latest handoff to `.sema/handoffs/latest.md`.
- [ ] Implement `sema handoff create | list | show | copy` CLI commands.
- [ ] Implement `sema-adapters` and `sema init`:
  - Safe, idempotent injection of `<!-- sema:start -->` block into `AGENTS.md`, `CLAUDE.md`, `.cursor/rules/sema.mdc`.
  - Safe JSON/TOML merging to register `sema mcp` for detected clients (Antigravity, Claude Code, Cursor, Codex, OpenCode, Windsurf).
- [ ] Implement `sema hook pre-edit`, `sema hook pre-exec`, `sema hook post-edit` (<5ms execution) and auto-wire for Claude Code / OpenCode.
- [ ] **Verification:** Real end-to-end test switching an in-progress task from Agent A to Agent B using `create_handoff` -> `pickup_handoff`, plus verifying a pre-edit hook blocks writing to another agent's leased file.

---

## Phase 4 — Live Dashboard (TUI + Local Web UI) & Optional Worktrees
**Goal:** Delightful developer visibility and control.

- [ ] Implement `sema top` (Ratatui live terminal dashboard): active agents, leased file tree, live CPU/RAM gauges, build queue, activity stream, one-key unlock/kill/handoff actions.
- [ ] Implement `sema ui` (embedded lightweight `axum` web UI on `127.0.0.1` with SSE live updates — zero npm build step required or pre-bundled single-file HTML/CSS/JS).
- [ ] Add optional `sema worktree create | list | merge` support for parallel isolated branches sharing the same Resource Guard.
- [ ] Packaging & release: GitHub Actions cross-compilation (Linux x86_64/aarch64, macOS Apple Silicon/Intel, Windows), Homebrew formula, `cargo install sema`, clear README with GIF demo.
