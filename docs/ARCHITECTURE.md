# Sema — System Architecture (Pure Rust)

## 1. High-Level Topology

Sema is distributed as a **single Pure Rust binary (`sema`)** backed by a clean Cargo workspace.

```text
sema (single CLI binary with subcommands)
 ├── sema daemon       # Runs the persistent local coordinator daemon
 ├── sema mcp          # Stdio MCP server bridge (spawned by each AI agent)
 ├── sema init         # Auto-configures project rules, MCP configs & hooks
 ├── sema hook ...     # Fast (<5ms) pre/post-tool hook entrypoint
 ├── sema run -- ...   # Resource-guarded command wrapper (build/test semaphore)
 ├── sema status       # Live view of agents, leases, CPU/RAM, heavy jobs, ports
 ├── sema handoff ...  # Create / inspect / copy / clear handoff snapshots
 ├── sema lease ...    # Manual list / release / force-unlock leases
 └── sema ui / tui     # Local web dashboard (127.0.0.1) or terminal UI
```

### Why Daemon + Thin MCP Bridge?
Most coding agents spawn MCP servers over **stdio** as child processes (one MCP process per agent window/session). If each MCP process managed state on its own, coordination would be fragile.
Instead:
- Every `sema mcp` process is a **thin, stateless bridge** translating MCP JSON-RPC calls to the single local **`sema daemon`** over a Unix Domain Socket (auto-starting the daemon on demand if it isn't running yet).
- The `sema daemon` is the **single source of truth** across all agents and workspaces on the machine.

---

## 2. Cargo Workspace Layout

```text
sema/
├── Cargo.toml                 # Workspace manifest
├── crates/
│   ├── sema-core/             # Domain models, conflict engine, config, error types, IPC protocol
│   ├── sema-store/            # SQLite (WAL) persistence layer & migrations
│   ├── sema-guard/            # OS resource monitor (sysinfo), heavy-job queue, port & process tracker
│   ├── sema-watcher/          # Filesystem watcher (notify) for rogue edit & conflict detection
│   ├── sema-daemon/           # Async daemon (tokio), Unix socket / HTTP IPC server, lease reaper
│   ├── sema-mcp/              # Model Context Protocol server (stdio + Streamable HTTP/SSE)
│   ├── sema-adapters/         # Auto-config generators for Antigravity, Claude Code, Cursor, Codex, OpenCode, etc.
│   ├── sema-ui/               # Optional lightweight embedded Web UI (axum + embedded static HTML/JS) &/or Ratatui TUI
│   └── sema-cli/              # Main binary (`sema`) tying all crates together via clap
└── docs/
```

---

## 3. Recommended Pure Rust Crates

| Responsibility | Crate(s) | Notes |
|---|---|---|
| Async runtime | `tokio` | `rt-multi-thread`, `net`, `sync`, `time`, `process`, `signal` |
| CLI parsing | `clap` (derive) | Clean subcommands and shell completions |
| Serialization & IPC | `serde`, `serde_json` | Length-prefixed or newline-delimited JSON-RPC over Unix socket |
| Persistence | `rusqlite` (`bundled`) | Zero external system SQLite dependency; WAL mode |
| OS Metrics & Processes | `sysinfo` | Cross-platform CPU, RAM, swap, load avg, process tree inspection |
| Filesystem Watching | `notify`, `notify-debouncer-mini` | Detect edits outside MCP leases |
| Glob & Path Matching | `globset`, `ignore` | Overlap detection between file paths, directories, and globs |
| Local HTTP / Dashboard | `axum` (optional feature) | Embedded lightweight UI + optional HTTP MCP transport |
| Terminal UI (optional) | `ratatui`, `crossterm` | Zero-browser live monitor (`sema top` / `sema tui`) |
| Logging & Diagnostics | `tracing`, `tracing-subscriber` | Structured logs to `~/.local/state/sema/daemon.log` (never pollute MCP stdout!) |
| IDs & Time | `uuid` (v7), `chrono` | Sortable IDs and UTC timestamps |
| Errors | `thiserror`, `anyhow` | Clean library vs binary error handling |

> **Critical MCP Rule:** When running `sema mcp` over stdio, `stdout` is strictly reserved for JSON-RPC frames. All logs MUST go to `stderr` or the daemon log file.

---

## 4. Storage & Runtime Paths

Following XDG conventions on Linux (and standard equivalents on macOS/Windows):

- **Global Daemon State & Socket:**
  - Socket: `$XDG_RUNTIME_DIR/sema/daemon.sock` (fallback `~/.local/state/sema/daemon.sock`, mode `0600`)
  - Database: `~/.local/state/sema/sema.db` (SQLite, `PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;`)
  - Logs: `~/.local/state/sema/daemon.log`
- **Per-Project Configuration (checked into repo or local):**
  - `.sema/config.toml` — Project-specific thresholds (max concurrent heavy builds, CPU/RAM limits, protected files, heavy command patterns).
  - `.sema/handoffs/` (optional gitignored export) — Human-readable Markdown mirror of the latest handoff for quick copy-paste.

---

## 5. SQLite Data Model (Core Schema)

```sql
-- Canonicalized workspaces (git root or project directory)
CREATE TABLE workspaces (
    id              TEXT PRIMARY KEY,
    root_path       TEXT NOT NULL UNIQUE,
    name            TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

-- Connected agent sessions
CREATE TABLE agents (
    id              TEXT PRIMARY KEY,          -- UUIDv7
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    client_name     TEXT NOT NULL,             -- e.g. 'antigravity', 'claude-code', 'cursor', 'codex', 'opencode'
    display_name    TEXT NOT NULL,             -- e.g. 'claude-code#2'
    pid             INTEGER,                   -- Optional OS PID for liveness check
    current_task    TEXT,                      -- Short description of what this agent is doing
    worktree_path   TEXT,                      -- NULL if shared working tree, or path to git worktree
    status          TEXT NOT NULL,             -- 'active' | 'idle' | 'blocked' | 'disconnected'
    last_heartbeat  INTEGER NOT NULL,          -- Unix epoch seconds
    registered_at   INTEGER NOT NULL
);

-- Time-bounded file / directory / glob leases
CREATE TABLE file_leases (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    path_pattern    TEXT NOT NULL,             -- Normalized workspace-relative path or glob (e.g. 'src/auth.rs', 'src/api/**')
    mode            TEXT NOT NULL,             -- 'exclusive' (write) | 'shared' (read/watch)
    intent          TEXT NOT NULL,             -- Why the agent holds this lease
    acquired_at     INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL           -- Auto-reaped when now > expires_at
);

-- Shared activity / change log across all agents
CREATE TABLE activity_log (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT,                      -- NULL for filesystem watcher / system events
    client_name     TEXT NOT NULL,
    event_type      TEXT NOT NULL,             -- 'claim' | 'release' | 'edit_summary' | 'conflict' | 'job_start' | 'job_end' | 'handoff' | 'note'
    paths_json      TEXT,                      -- JSON array of affected relative paths
    summary         TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

-- Heavy builds, tests, and managed background processes
CREATE TABLE heavy_jobs (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT REFERENCES agents(id) ON DELETE SET NULL,
    command         TEXT NOT NULL,
    category        TEXT NOT NULL,             -- 'build' | 'test' | 'dev_server' | 'docker' | 'custom'
    pid             INTEGER,
    pgid            INTEGER,                   -- Process group ID for clean subtree termination
    status          TEXT NOT NULL,             -- 'queued' | 'running' | 'completed' | 'failed' | 'cancelled'
    cpu_weight      INTEGER NOT NULL DEFAULT 1,-- Permits required from the semaphore
    ports_json      TEXT,                      -- JSON array of expected/detected localhost ports
    queued_at       INTEGER NOT NULL,
    started_at      INTEGER,
    finished_at     INTEGER,
    exit_code       INTEGER
);

-- Standardized Handoff Snapshots for seamless agent switching
CREATE TABLE handoffs (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    from_agent_id   TEXT,
    from_client     TEXT NOT NULL,
    to_client_hint  TEXT,                      -- Optional preferred target agent
    title           TEXT NOT NULL,
    goal            TEXT NOT NULL,
    git_branch      TEXT,
    git_commit      TEXT,
    touched_files   TEXT NOT NULL,             -- JSON array
    completed_json  TEXT NOT NULL,             -- JSON array of completed steps
    remaining_json  TEXT NOT NULL,             -- JSON array of next steps
    blockers_json   TEXT NOT NULL,             -- JSON array of errors/notes/decisions
    resume_prompt   TEXT NOT NULL,             -- Ready-to-execute instruction for the next agent
    status          TEXT NOT NULL,             -- 'open' | 'picked_up' | 'archived'
    picked_up_by    TEXT,
    created_at      INTEGER NOT NULL,
    picked_up_at    INTEGER
);
```

---

## 6. Core Engines — Detailed Design

### 6.1 Lease & Conflict Engine (`sema-core`)
- **Path Normalization:** All paths are canonicalized relative to the workspace root with forward slashes (`/`) and traversal (`..`) rejected.
- **Overlap Semantics:** Two leases conflict if at least one is `exclusive` and their targets intersect:
  - Exact match (`src/main.rs` vs `src/main.rs`)
  - Parent/child directory containment (`src/auth/` vs `src/auth/jwt.rs`)
  - Glob overlap (`src/auth/**` vs `src/auth/login.rs`)
  - Worktree awareness: Two agents operating in **different** `worktree_path`s do NOT block each other's file leases (though they still share the **Resource Guard** and **Activity Feed**!).
- **TTL & Heartbeat Reaper:**
  - Default lease TTL: `300s` (5 minutes), configurable.
  - Every MCP call from an agent automatically refreshes `last_heartbeat` and extends its active leases.
  - A background daemon task runs every `5s` to:
    1. Expire leases past `expires_at`.
    2. Check OS PID liveness (if registered) and mark dead agents `disconnected`, releasing their leases immediately.

### 6.2 Resource Guard & Build Semaphore (`sema-guard`)
Protects the machine from freezing, OOM, and thermal/reboot crashes:
- **System Telemetry Loop (every 1–2s):** Tracks total CPU usage %, available RAM MB / %, swap usage %, and system load average using `sysinfo`.
- **Configurable Guard Policy (`.sema/config.toml`):**
  ```toml
  [resources]
  max_heavy_slots = 1              # Default: only 1 heavy build/test at a time
  max_cpu_percent = 80.0           # Defer new heavy jobs if CPU > 80%
  min_free_ram_mb = 1536           # Defer new heavy jobs if free RAM < 1.5 GB
  heavy_command_patterns = [
    "cargo build", "cargo test", "cargo check", "cargo clippy",
    "npm run build", "pnpm build", "yarn build", "next build", "vite build", "tsc",
    "flutter build", "gradle", "./gradlew", "mvn ",
    "pytest", "playwright", "docker build", "make"
  ]
  ```
- **How Heavy Commands Are Managed:**
  1. **Via MCP (`run_heavy_command` or `acquire_job_slot`):** Agent requests a slot. If a slot is busy or CPU/RAM is above threshold, Sema either:
     - **Queues** the request (blocking cleanly until the slot frees up, up to `wait_timeout_secs`), OR
     - Returns a structured `BUSY` response telling the agent *exactly* which agent is running which command and current CPU/RAM stats so it can work on non-heavy tasks first.
  2. **Via CLI Wrapper (`sema run -- cargo test`):** Usable directly in hooks or agent shell commands; runs the command in its own process group (`PGID`), optionally at lower priority (`nice`), streams output, and releases the slot automatically even on `Ctrl+C` or crash.
  3. **Background Process & Port Registry:** Tracks long-running dev servers (`npm run dev`, `cargo watch`, `uvicorn`) so Agent B sees "Port 3000 is already serving `frontend` (started by Cursor)" instead of spawning a duplicate server!
  4. **Rogue Process Detection:** `sysinfo` scans processes whose working directory is inside a managed workspace and flags untracked heavy builds in `workspace_status` so agents still know the CPU is under load.

### 6.3 Filesystem Watcher (`sema-watcher`)
Even if an agent ignores MCP and writes directly to disk:
- Watches managed workspaces (respecting `.gitignore`, `.git/objects`, `target/`, `node_modules/`).
- If a file currently leased by Agent A is modified externally while no write-release happened:
  - Records a `conflict` event in `activity_log`.
  - Attaches a warning banner to Agent A's next MCP response (`"WARNING: src/auth.rs was modified externally while you held a lease — re-read before overwriting"`).
  - Surfaces an alert in the CLI / Dashboard.

### 6.4 Handoff Engine (`sema-core`)
Switching from Agent A (e.g., Claude Code hitting rate limit) to Agent B (e.g., Antigravity or Codex):
1. Agent A calls `create_handoff(...)` (or the user runs `sema handoff create`).
2. Sema enriches the handoff automatically with live Git metadata (`branch`, `HEAD`, `git status --short`, recent `activity_log` entries, active ports/dev servers, and currently leased files).
3. Sema optionally releases Agent A's leases (or marks them transferable to the picking-up agent).
4. Agent B calls `pickup_handoff()` (or user pastes a tiny prompt: *"Call sema `pickup_handoff` and continue the task"*).
5. Agent B immediately receives the full structured context + automatically inherits the relevant file leases.
