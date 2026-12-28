# Sema — MCP Server & Tool Specification

`sema mcp` implements the **Model Context Protocol (MCP)** over `stdio` (primary, universal across all coding agents) and optionally Streamable HTTP on `127.0.0.1` (for multi-client GUI setups).

Every connected agent receives a session identity automatically (or explicitly via `register_agent`).

---

## 1. MCP Tools

### 1.1 `register_agent`
Registers or updates the current agent's identity and current task. (Auto-invoked lazily with defaults if an agent calls another tool first.)

**Input:**
```json
{
  "workspace_path": "/abs/path/to/repo",
  "client_name": "antigravity | claude-code | cursor | codex | opencode | windsurf | custom",
  "task": "Implement JWT refresh endpoint",
  "worktree_path": null
}
```
**Output:**
```json
{
  "agent_id": "0194...",
  "display_name": "antigravity#1",
  "workspace_id": "ws_...",
  "active_peers": 2,
  "open_handoffs": 1
}
```

---

### 1.2 `workspace_status`
Gives the agent immediate situational awareness before starting any work.

**Input:**
```json
{
  "workspace_path": "/abs/path/to/repo",
  "include_recent_activity": 15
}
```
**Output:**
```json
{
  "agents": [
    {
      "display_name": "claude-code#1",
      "task": "Refactoring payment webhook handler",
      "status": "active",
      "leased_paths": ["src/billing/**"],
      "last_seen_secs_ago": 4
    }
  ],
  "active_leases": [
    {
      "path_pattern": "src/billing/**",
      "owner": "claude-code#1",
      "mode": "exclusive",
      "intent": "Splitting Stripe webhook verification",
      "expires_in_secs": 240
    }
  ],
  "resources": {
    "cpu_percent": 34.2,
    "ram_used_mb": 9420,
    "ram_free_mb": 6580,
    "heavy_slots_used": 1,
    "heavy_slots_max": 1,
    "can_run_heavy_job": false
  },
  "running_jobs": [
    {
      "id": "job_...",
      "owner": "claude-code#1",
      "command": "cargo test --workspace",
      "category": "test",
      "running_secs": 18
    }
  ],
  "active_services": [
    {
      "command": "npm run dev",
      "owner": "cursor#1",
      "ports": [3000]
    }
  ],
  "open_handoffs": [
    {
      "id": "ho_...",
      "from_client": "codex",
      "title": "Fix OAuth callback redirect bug",
      "created_secs_ago": 120
    }
  ],
  "recent_activity": [],
  "warnings": []
}
```

---

### 1.3 `claim_files`
Acquires an `exclusive` (write) or `shared` (read) lease on one or more workspace-relative paths or globs. **Atomic:** either all requested paths are granted, or none are granted and all conflicts are returned.

**Input:**
```json
{
  "paths": ["src/auth/jwt.rs", "src/auth/mod.rs"],
  "mode": "exclusive",
  "intent": "Adding refresh token rotation",
  "ttl_secs": 300
}
```
**Output (Granted):**
```json
{
  "granted": true,
  "lease_ids": ["ls_1", "ls_2"],
  "expires_in_secs": 300
}
```
**Output (Conflict):**
```json
{
  "granted": false,
  "conflicts": [
    {
      "requested_path": "src/auth/mod.rs",
      "held_by": "cursor#1",
      "held_pattern": "src/auth/**",
      "mode": "exclusive",
      "intent": "Updating auth module exports",
      "expires_in_secs": 185
    }
  ],
  "advice": "Do not edit conflicting files. Work on non-conflicting files, wait, or ask the user."
}
```

---

### 1.4 `release_files`
Releases leases after edits are complete and records a concise summary so all peer agents know what changed.

**Input:**
```json
{
  "paths": ["src/auth/jwt.rs", "src/auth/mod.rs"],
  "release_all": false,
  "summary": "Added refresh_token() and rotated signing key validation; exports updated in mod.rs"
}
```
**Output:**
```json
{
  "released_count": 2,
  "logged": true
}
```

---

### 1.5 `log_note`
Posts a short coordination note to the shared activity feed without acquiring/releasing leases (e.g., "Schema migration applied", "API response shape changed for `/v1/users`").

**Input:**
```json
{
  "summary": "Updated /v1/users response to include role field",
  "paths": ["src/api/users.rs"]
}
```

---

### 1.6 `acquire_job_slot` & `release_job_slot` (Resource Guard)
Coordinates heavy builds, tests, Docker builds, or CPU/RAM-intensive scripts.

**`acquire_job_slot` Input:**
```json
{
  "command": "cargo test --workspace",
  "category": "build | test | docker | custom",
  "wait": true,
  "wait_timeout_secs": 120
}
```
**Output (Granted):**
```json
{
  "granted": true,
  "job_id": "job_...",
  "cpu_percent": 22.5,
  "ram_free_mb": 7200
}
```
**Output (Denied / Timed Out):**
```json
{
  "granted": false,
  "reason": "heavy_slot_busy | cpu_threshold_exceeded | low_memory",
  "blocking_jobs": [
    {
      "owner": "claude-code#1",
      "command": "cargo build --release",
      "running_secs": 42
    }
  ],
  "resources": {
    "cpu_percent": 91.4,
    "ram_free_mb": 980
  },
  "advice": "Defer this heavy command until the active build completes or system load drops."
}
```

### 1.7 `register_service` / `stop_service`
Registers long-running background services (dev servers, watchers, databases) and their ports so other agents reuse them instead of spawning conflicting instances.

**Input:**
```json
{
  "command": "npm run dev",
  "ports": [3000],
  "pid": 41822,
  "note": "Frontend Vite dev server"
}
```

---

### 1.8 `create_handoff`
Saves a rich, structured handoff snapshot so the user can seamlessly move the task to another coding agent.

**Input:**
```json
{
  "title": "Finish OAuth PKCE flow",
  "goal": "Implement PKCE challenge verification and add integration tests",
  "completed": [
    "Added code_verifier generation in src/oauth/pkce.rs",
    "Updated callback route signature"
  ],
  "remaining": [
    "Verify code_challenge against stored session",
    "Add unit tests for invalid verifier"
  ],
  "blockers": [
    "Session store currently lacks TTL cleanup; do not refactor session store in this PR"
  ],
  "resume_prompt": "Continue implementing PKCE verification in src/oauth/callback.rs and run targeted tests.",
  "to_client_hint": "antigravity",
  "release_my_leases": true
}
```
**Output:**
```json
{
  "handoff_id": "ho_0194...",
  "markdown_path": ".sema/handoffs/latest.md",
  "git_branch": "feat/oauth-pkce",
  "touched_files": ["src/oauth/pkce.rs", "src/oauth/callback.rs"]
}
```

---

### 1.9 `pickup_handoff`
Retrieves the latest open handoff (or a specific `handoff_id`), marks it as picked up by the calling agent, and optionally claims the relevant files automatically.

**Input:**
```json
{
  "handoff_id": null,
  "auto_claim_files": true
}
```
**Output:**
Full structured handoff payload + live git status + active peer summary so the new agent resumes in a single turn.

---

## 2. MCP Resources (Read-Only Live Views)

Agents that support MCP Resources can also subscribe to or read:
- `sema://workspace/status` — Live JSON snapshot of active agents, leases, and system load.
- `sema://workspace/activity` — Last 50 coordination events across all agents.
- `sema://workspace/handoff/latest` — Latest open handoff in clean Markdown.
- `sema://system/resources` — Real-time CPU, RAM, swap, and running heavy jobs.

---

## 3. Standard Agent Workflow (What Rules Instruct Agents To Do)

1. **On task start:** Call `workspace_status` (and `pickup_handoff` if continuing from another tool).
2. **Before editing files:** Call `claim_files` with the target paths and short intent. Respect conflicts.
3. **Before running heavy builds/tests:** Call `acquire_job_slot` (or run via `sema run -- <cmd>`). Never launch duplicate dev servers if `active_services` already lists one.
4. **After editing:** Call `release_files` with a 1–2 sentence summary of what changed.
5. **When pausing / switching tools / hitting rate limits:** Call `create_handoff`.
