//! SQLite schema definition and versioned migrations for Sema.

pub const SCHEMA_VERSION: i64 = 1;

/// Initial schema matching `docs/ARCHITECTURE.md` §5.
pub const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS workspaces (
    id          TEXT PRIMARY KEY,
    root_path   TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agents (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    client_name     TEXT NOT NULL,
    display_name    TEXT NOT NULL,
    pid             INTEGER,
    current_task    TEXT,
    worktree_path   TEXT,
    status          TEXT NOT NULL,
    last_heartbeat  INTEGER NOT NULL,
    registered_at   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agents_workspace_status
    ON agents(workspace_id, status);

CREATE TABLE IF NOT EXISTS file_leases (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    path_pattern    TEXT NOT NULL,
    mode            TEXT NOT NULL,
    intent          TEXT NOT NULL,
    acquired_at     INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_file_leases_workspace_expires
    ON file_leases(workspace_id, expires_at);

CREATE INDEX IF NOT EXISTS idx_file_leases_agent
    ON file_leases(agent_id);

CREATE TABLE IF NOT EXISTS activity_log (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT,
    client_name     TEXT NOT NULL,
    event_type      TEXT NOT NULL,
    paths_json      TEXT,
    summary         TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_activity_log_workspace_created
    ON activity_log(workspace_id, created_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS heavy_jobs (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    agent_id        TEXT REFERENCES agents(id) ON DELETE SET NULL,
    command         TEXT NOT NULL,
    category        TEXT NOT NULL,
    pid             INTEGER,
    pgid            INTEGER,
    status          TEXT NOT NULL,
    cpu_weight      INTEGER NOT NULL DEFAULT 1,
    ports_json      TEXT,
    queued_at       INTEGER NOT NULL,
    started_at      INTEGER,
    finished_at     INTEGER,
    exit_code       INTEGER
);

CREATE INDEX IF NOT EXISTS idx_heavy_jobs_workspace_status
    ON heavy_jobs(workspace_id, status);

CREATE TABLE IF NOT EXISTS handoffs (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    from_agent_id   TEXT,
    from_client     TEXT NOT NULL,
    to_client_hint  TEXT,
    title           TEXT NOT NULL,
    goal            TEXT NOT NULL,
    git_branch      TEXT,
    git_commit      TEXT,
    touched_files   TEXT NOT NULL,
    completed_json  TEXT NOT NULL,
    remaining_json  TEXT NOT NULL,
    blockers_json   TEXT NOT NULL,
    resume_prompt   TEXT NOT NULL,
    status          TEXT NOT NULL,
    picked_up_by    TEXT,
    created_at      INTEGER NOT NULL,
    picked_up_at    INTEGER
);

CREATE INDEX IF NOT EXISTS idx_handoffs_workspace_status
    ON handoffs(workspace_id, status, created_at DESC);
"#;
