//! SQLite (WAL) persistence layer with atomic transactional coordination state.

pub mod schema;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sema_core::conflict::{
    LeaseSpec, leases_conflict, normalize_pattern, normalize_workspace_relative,
};
use sema_core::handoff::{inspect_git_context, render_handoff_markdown};
use sema_core::ipc::{
    AcquireJobSlotParams, ActiveServiceView, AgentStatusView, BlockingJobView, CheckEditHookParams,
    ClaimFilesParams, ClaimFilesResult, CreateHandoffParams, CreateHandoffResult, HookDecision,
    LeaseListResult, LeaseView, ListHandoffsParams, ListHandoffsResult, ListLeasesParams,
    LogNoteParams, LogNoteResult, OpenHandoffSummary, PickupHandoffParams, PickupHandoffResult,
    PortConflictView, PostEditHookParams, RegisterAgentParams, RegisterAgentResult,
    RegisterServiceParams, RegisterServiceResult, ReleaseFilesParams, ReleaseFilesResult,
    RunningJobView, ShowHandoffParams, ShowHandoffResult, StopServiceParams, StopServiceResult,
    UnlockLeaseParams, UnlockLeaseResult, WorkspaceStatusParams, WorkspaceStatusResult,
};
use sema_core::paths::canonicalize_workspace_root;
use sema_core::{
    ActivityEvent, AgentStatus, EventType, Handoff, HandoffStatus, LeaseConflict, LeaseMode,
    ResourceSnapshot, Result, SemaConfig, SemaError, Workspace,
};
use uuid::Uuid;

/// Summary of items cleaned up by a background reaper pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReapReport {
    pub expired_leases: usize,
    pub disconnected_agents: usize,
    pub released_dead_agent_leases: usize,
}

/// Persistent SQLite-backed store for Sema workspaces, agents, leases, activity, jobs, and handoffs.
pub struct SemaStore {
    conn: Connection,
    db_path: Option<PathBuf>,
}

impl fmt::Debug for SemaStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemaStore")
            .field("db_path", &self.db_path)
            .finish()
    }
}

/// Returns the current UTC Unix timestamp in seconds.
#[must_use]
pub fn now_unix_secs() -> i64 {
    Utc::now().timestamp()
}

fn map_sql_err(err: rusqlite::Error) -> SemaError {
    SemaError::Storage(err.to_string())
}

impl SemaStore {
    /// Opens or creates a SQLite database at `db_path`, configures WAL mode, and runs migrations.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path).map_err(map_sql_err)?;
        let mut store = Self {
            conn,
            db_path: Some(db_path.to_path_buf()),
        };
        store.configure_and_migrate()?;
        Ok(store)
    }

    /// Opens an in-memory SQLite database (useful for deterministic unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(map_sql_err)?;
        let mut store = Self {
            conn,
            db_path: None,
        };
        store.configure_and_migrate()?;
        Ok(store)
    }

    fn configure_and_migrate(&mut self) -> Result<()> {
        self.conn
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA synchronous = NORMAL;",
            )
            .map_err(map_sql_err)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute_batch(schema::MIGRATION_V1)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![schema::SCHEMA_VERSION, now_unix_secs()],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Registers a new agent session or refreshes an existing one.
    pub fn register_agent(&mut self, params: &RegisterAgentParams) -> Result<RegisterAgentResult> {
        self.register_agent_at(params, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::register_agent`].
    pub fn register_agent_at(
        &mut self,
        req: &RegisterAgentParams,
        now: i64,
    ) -> Result<RegisterAgentResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let workspace_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());

        let client_name = normalize_client_name(&req.client_name);
        let worktree = req
            .worktree_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let workspace = ensure_workspace_tx(&tx, &root_str, &workspace_name, now)?;

        let (agent_id, display_name) = if let Some(existing_id) = req.agent_id.as_deref() {
            let existing: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, display_name FROM agents WHERE id = ?1 AND workspace_id = ?2",
                    params![existing_id, &workspace.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?;

            if let Some((id, disp)) = existing {
                tx.execute(
                    "UPDATE agents
                     SET current_task = COALESCE(?1, current_task),
                         worktree_path = COALESCE(?2, worktree_path),
                         pid = COALESCE(?3, pid),
                         status = 'active',
                         last_heartbeat = ?4
                     WHERE id = ?5",
                    params![req.task, worktree, req.pid.map(i64::from), now, &id],
                )
                .map_err(map_sql_err)?;
                (id, disp)
            } else {
                insert_new_agent_tx(
                    &tx,
                    &workspace.id,
                    &client_name,
                    req,
                    worktree.as_deref(),
                    now,
                )?
            }
        } else {
            insert_new_agent_tx(
                &tx,
                &workspace.id,
                &client_name,
                req,
                worktree.as_deref(),
                now,
            )?
        };

        let active_peers: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM agents
                 WHERE workspace_id = ?1 AND status != 'disconnected' AND id != ?2",
                params![&workspace.id, &agent_id],
                |row| row.get(0),
            )
            .map_err(map_sql_err)?;

        let open_handoffs: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM handoffs WHERE workspace_id = ?1 AND status = 'open'",
                params![&workspace.id],
                |row| row.get(0),
            )
            .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;

        Ok(RegisterAgentResult {
            agent_id,
            display_name,
            workspace_id: workspace.id,
            active_peers: usize::try_from(active_peers).unwrap_or(0),
            open_handoffs: usize::try_from(open_handoffs).unwrap_or(0),
        })
    }

    /// Refreshes an agent's heartbeat and extends its currently active leases.
    pub fn heartbeat(&mut self, agent_id: &str, default_ttl_secs: u64) -> Result<()> {
        self.heartbeat_at(agent_id, default_ttl_secs, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::heartbeat`].
    pub fn heartbeat_at(&mut self, agent_id: &str, default_ttl_secs: u64, now: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let updated = tx
            .execute(
                "UPDATE agents SET last_heartbeat = ?1, status = 'active'
                 WHERE id = ?2 AND status != 'disconnected'",
                params![now, agent_id],
            )
            .map_err(map_sql_err)?;

        if updated == 0 {
            return Err(SemaError::NotFound {
                entity: "agent",
                id: agent_id.to_string(),
            });
        }

        let new_expiry = now.saturating_add(i64::try_from(default_ttl_secs).unwrap_or(300));
        tx.execute(
            "UPDATE file_leases SET expires_at = MAX(expires_at, ?1)
             WHERE agent_id = ?2 AND expires_at > ?3",
            params![new_expiry, agent_id, now],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Marks an agent as disconnected and immediately releases all of its active leases.
    pub fn disconnect_agent(&mut self, agent_id: &str) -> Result<usize> {
        self.disconnect_agent_at(agent_id, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::disconnect_agent`].
    pub fn disconnect_agent_at(&mut self, agent_id: &str, now: i64) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let meta: Option<(String, String)> = tx
            .query_row(
                "SELECT workspace_id, display_name FROM agents WHERE id = ?1",
                params![agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?;

        let Some((workspace_id, display_name)) = meta else {
            return Ok(0);
        };

        let released_paths = collect_agent_lease_paths_tx(&tx, agent_id)?;
        let released = tx
            .execute(
                "DELETE FROM file_leases WHERE agent_id = ?1",
                params![agent_id],
            )
            .map_err(map_sql_err)?;

        tx.execute(
            "UPDATE agents SET status = 'disconnected', last_heartbeat = ?1 WHERE id = ?2",
            params![now, agent_id],
        )
        .map_err(map_sql_err)?;

        if !released_paths.is_empty() {
            let paths_json = serde_json::to_string(&released_paths)?;
            tx.execute(
                "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    workspace_id,
                    agent_id,
                    display_name,
                    EventType::Release.as_str(),
                    paths_json,
                    "Session disconnected; released active file leases automatically",
                    now
                ],
            )
            .map_err(map_sql_err)?;
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(released)
    }

    /// Atomically claims one or more workspace-relative paths or globs.
    ///
    /// Either ALL requested paths are granted, or NONE are granted and every conflict is reported.
    pub fn claim_files(&mut self, req: &ClaimFilesParams) -> Result<ClaimFilesResult> {
        self.claim_files_at(req, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::claim_files`].
    pub fn claim_files_at(&mut self, req: &ClaimFilesParams, now: i64) -> Result<ClaimFilesResult> {
        if req.paths.is_empty() {
            return Err(SemaError::InvalidPath {
                path: String::new(),
                reason: "at least one path is required to claim files".to_string(),
            });
        }

        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let config = SemaConfig::load_for_workspace(&root_path)?;
        let ttl_secs = config.effective_ttl_secs(req.ttl_secs);
        let expires_at = now.saturating_add(i64::try_from(ttl_secs).unwrap_or(300));

        // Normalize and deduplicate requested paths while preserving order.
        let mut normalized_paths = Vec::with_capacity(req.paths.len());
        let mut seen = HashSet::new();
        for raw in &req.paths {
            let norm = normalize_workspace_relative(raw, &root_path)?;
            if seen.insert(norm.clone()) {
                normalized_paths.push(norm);
            }
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let (workspace_id, display_name, requester_worktree): (String, String, Option<String>) = tx
            .query_row(
                "SELECT workspace_id, display_name, worktree_path FROM agents WHERE id = ?1",
                params![&req.agent_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "agent",
                id: req.agent_id.clone(),
            })?;

        // Reap expired leases in this workspace before checking conflicts.
        tx.execute(
            "DELETE FROM file_leases WHERE workspace_id = ?1 AND expires_at <= ?2",
            params![&workspace_id, now],
        )
        .map_err(map_sql_err)?;

        // Refresh requester heartbeat.
        tx.execute(
            "UPDATE agents SET last_heartbeat = ?1, status = 'active' WHERE id = ?2",
            params![now, &req.agent_id],
        )
        .map_err(map_sql_err)?;

        // Load all currently active leases in the workspace.
        let existing_leases = load_active_leases_tx(&tx, &workspace_id, now)?;

        // Check every requested path against every active lease.
        let mut conflicts = Vec::new();
        for requested_path in &normalized_paths {
            let requested_spec = LeaseSpec {
                agent_id: &req.agent_id,
                worktree_path: requester_worktree.as_deref(),
                mode: req.mode,
                pattern: requested_path,
            };
            for lease in &existing_leases {
                let held_spec = LeaseSpec {
                    agent_id: &lease.agent_id,
                    worktree_path: lease.worktree_path.as_deref(),
                    mode: lease.mode,
                    pattern: &lease.path_pattern,
                };
                if leases_conflict(&requested_spec, &held_spec)? {
                    conflicts.push(LeaseConflict {
                        requested_path: requested_path.clone(),
                        held_by: lease.owner_display_name.clone(),
                        held_pattern: lease.path_pattern.clone(),
                        mode: lease.mode,
                        intent: lease.intent.clone(),
                        expires_in_secs: (lease.expires_at - now).max(0),
                    });
                }
            }
        }

        if !conflicts.is_empty() {
            // Rollback implicitly on tx drop — zero leases inserted!
            return Ok(ClaimFilesResult::Conflict {
                granted: false,
                conflicts,
                advice: "Do not edit conflicting files. Work on non-conflicting files, wait, or ask the user.".to_string(),
            });
        }

        // No conflicts: insert or renew every requested lease atomically.
        let mut lease_ids = Vec::with_capacity(normalized_paths.len());
        for pattern in &normalized_paths {
            let existing_own_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM file_leases
                     WHERE workspace_id = ?1 AND agent_id = ?2 AND path_pattern = ?3",
                    params![&workspace_id, &req.agent_id, pattern],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;

            let lease_id = if let Some(id) = existing_own_id {
                tx.execute(
                    "UPDATE file_leases
                     SET mode = ?1, intent = ?2, acquired_at = ?3, expires_at = ?4
                     WHERE id = ?5",
                    params![req.mode.as_str(), &req.intent, now, expires_at, &id],
                )
                .map_err(map_sql_err)?;
                id
            } else {
                let id = format!("ls_{}", Uuid::now_v7());
                tx.execute(
                    "INSERT INTO file_leases
                     (id, workspace_id, agent_id, path_pattern, mode, intent, acquired_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        &id,
                        &workspace_id,
                        &req.agent_id,
                        pattern,
                        req.mode.as_str(),
                        &req.intent,
                        now,
                        expires_at
                    ],
                )
                .map_err(map_sql_err)?;
                id
            };
            lease_ids.push(lease_id);
        }

        let paths_json = serde_json::to_string(&normalized_paths)?;
        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &workspace_id,
                &req.agent_id,
                &display_name,
                EventType::Claim.as_str(),
                paths_json,
                &req.intent,
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;

        Ok(ClaimFilesResult::Granted {
            granted: true,
            lease_ids,
            expires_in_secs: ttl_secs,
        })
    }

    /// Releases specified (or all) leases held by an agent and records an activity summary.
    pub fn release_files(&mut self, req: &ReleaseFilesParams) -> Result<ReleaseFilesResult> {
        self.release_files_at(req, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::release_files`].
    pub fn release_files_at(
        &mut self,
        req: &ReleaseFilesParams,
        now: i64,
    ) -> Result<ReleaseFilesResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let (workspace_id, display_name): (String, String) = tx
            .query_row(
                "SELECT workspace_id, display_name FROM agents WHERE id = ?1",
                params![&req.agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "agent",
                id: req.agent_id.clone(),
            })?;

        tx.execute(
            "UPDATE agents SET last_heartbeat = ?1, status = 'active' WHERE id = ?2",
            params![now, &req.agent_id],
        )
        .map_err(map_sql_err)?;

        let mut released_paths = Vec::new();
        let released_count = if req.release_all {
            released_paths = collect_agent_lease_paths_tx(&tx, &req.agent_id)?;
            tx.execute(
                "DELETE FROM file_leases WHERE workspace_id = ?1 AND agent_id = ?2",
                params![&workspace_id, &req.agent_id],
            )
            .map_err(map_sql_err)?
        } else {
            let mut count = 0usize;
            for raw in &req.paths {
                let norm = normalize_workspace_relative(raw, &root_path)?;
                let deleted = tx
                    .execute(
                        "DELETE FROM file_leases
                         WHERE workspace_id = ?1 AND agent_id = ?2 AND path_pattern = ?3",
                        params![&workspace_id, &req.agent_id, &norm],
                    )
                    .map_err(map_sql_err)?;
                if deleted > 0 {
                    released_paths.push(norm);
                    count += deleted;
                }
            }
            count
        };

        let summary_trimmed = req
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let logged = if released_count > 0 || summary_trimmed.is_some() {
            let (event_type, summary_text) = match summary_trimmed {
                Some(text) => (EventType::EditSummary, text.to_string()),
                None => (
                    EventType::Release,
                    format!("Released {released_count} file lease(s)"),
                ),
            };
            let paths_json = serde_json::to_string(&released_paths)?;
            tx.execute(
                "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &workspace_id,
                    &req.agent_id,
                    &display_name,
                    event_type.as_str(),
                    paths_json,
                    summary_text,
                    now
                ],
            )
            .map_err(map_sql_err)?;
            true
        } else {
            false
        };

        tx.commit().map_err(map_sql_err)?;

        Ok(ReleaseFilesResult {
            released_count,
            logged,
        })
    }

    /// Posts a coordination note to the workspace's shared activity feed.
    pub fn log_note(&mut self, req: &LogNoteParams) -> Result<LogNoteResult> {
        self.log_note_at(req, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::log_note`].
    pub fn log_note_at(&mut self, req: &LogNoteParams, now: i64) -> Result<LogNoteResult> {
        let summary = req.summary.trim();
        if summary.is_empty() {
            return Err(SemaError::Protocol("summary cannot be empty".to_string()));
        }

        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let mut normalized_paths = Vec::with_capacity(req.paths.len());
        for raw in &req.paths {
            normalized_paths.push(normalize_workspace_relative(raw, &root_path)?);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let (workspace_id, display_name): (String, String) = tx
            .query_row(
                "SELECT workspace_id, display_name FROM agents WHERE id = ?1",
                params![&req.agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "agent",
                id: req.agent_id.clone(),
            })?;

        tx.execute(
            "UPDATE agents SET last_heartbeat = ?1, status = 'active' WHERE id = ?2",
            params![now, &req.agent_id],
        )
        .map_err(map_sql_err)?;

        let paths_json = serde_json::to_string(&normalized_paths)?;
        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &workspace_id,
                &req.agent_id,
                &display_name,
                EventType::Note.as_str(),
                paths_json,
                summary,
                now
            ],
        )
        .map_err(map_sql_err)?;

        let event_id = tx.last_insert_rowid();
        tx.commit().map_err(map_sql_err)?;

        Ok(LogNoteResult {
            event_id,
            logged: true,
        })
    }

    /// Returns a complete situational snapshot of a workspace (agents, leases, jobs, handoffs, activity).
    pub fn workspace_status(
        &mut self,
        req: &WorkspaceStatusParams,
    ) -> Result<WorkspaceStatusResult> {
        self.workspace_status_at(req, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::workspace_status`].
    pub fn workspace_status_at(
        &mut self,
        req: &WorkspaceStatusParams,
        now: i64,
    ) -> Result<WorkspaceStatusResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let workspace_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());
        let config = SemaConfig::load_for_workspace(&root_path)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let workspace = ensure_workspace_tx(&tx, &root_str, &workspace_name, now)?;

        // Refresh caller heartbeat if supplied.
        if let Some(caller_id) = req.agent_id.as_deref() {
            let _ = tx.execute(
                "UPDATE agents SET last_heartbeat = ?1, status = 'active'
                 WHERE id = ?2 AND status != 'disconnected'",
                params![now, caller_id],
            );
        }

        // Reap expired leases before building the status snapshot.
        tx.execute(
            "DELETE FROM file_leases WHERE workspace_id = ?1 AND expires_at <= ?2",
            params![&workspace.id, now],
        )
        .map_err(map_sql_err)?;

        let leases_raw = load_active_leases_tx(&tx, &workspace.id, now)?;
        let mut leases_by_agent: HashMap<String, Vec<String>> = HashMap::new();
        let mut active_leases = Vec::with_capacity(leases_raw.len());
        for lease in leases_raw {
            leases_by_agent
                .entry(lease.agent_id.clone())
                .or_default()
                .push(lease.path_pattern.clone());
            active_leases.push(LeaseView {
                id: lease.id,
                path_pattern: lease.path_pattern,
                owner: lease.owner_display_name,
                agent_id: lease.agent_id,
                mode: lease.mode,
                intent: lease.intent,
                expires_in_secs: (lease.expires_at - now).max(0),
            });
        }

        // Load active/idle/blocked agents.
        let mut agents = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, display_name, client_name, current_task, worktree_path, status, last_heartbeat
                     FROM agents
                     WHERE workspace_id = ?1 AND status != 'disconnected'
                     ORDER BY registered_at ASC",
                )
                .map_err(map_sql_err)?;

            let rows = stmt
                .query_map(params![&workspace.id], |row| {
                    let id: String = row.get(0)?;
                    let display_name: String = row.get(1)?;
                    let client_name: String = row.get(2)?;
                    let task: Option<String> = row.get(3)?;
                    let worktree_path: Option<String> = row.get(4)?;
                    let status_str: String = row.get(5)?;
                    let last_heartbeat: i64 = row.get(6)?;
                    Ok((
                        id,
                        display_name,
                        client_name,
                        task,
                        worktree_path,
                        status_str,
                        last_heartbeat,
                    ))
                })
                .map_err(map_sql_err)?;

            for row in rows {
                let (id, display_name, client_name, task, worktree_path, status_str, last_hb) =
                    row.map_err(map_sql_err)?;
                let leased_paths = leases_by_agent.remove(&id).unwrap_or_default();
                agents.push(AgentStatusView {
                    id,
                    display_name,
                    client_name,
                    task,
                    worktree_path,
                    status: AgentStatus::from_db(&status_str).unwrap_or(AgentStatus::Active),
                    leased_paths,
                    last_seen_secs_ago: (now - last_hb).max(0),
                });
            }
        }

        // Load running heavy jobs & active dev services.
        let mut running_jobs = Vec::new();
        let mut active_services = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT j.id, COALESCE(a.display_name, 'system'), j.command, j.category, j.ports_json, COALESCE(j.started_at, j.queued_at)
                     FROM heavy_jobs j
                     LEFT JOIN agents a ON a.id = j.agent_id
                     WHERE j.workspace_id = ?1 AND j.status = 'running'
                     ORDER BY j.started_at ASC",
                )
                .map_err(map_sql_err)?;

            let rows = stmt
                .query_map(params![&workspace.id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })
                .map_err(map_sql_err)?;

            for row in rows {
                let (id, owner, command, category, ports_json, started_at) =
                    row.map_err(map_sql_err)?;
                if category == "dev_server" {
                    let ports: Vec<u16> = ports_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_default();
                    active_services.push(ActiveServiceView {
                        id,
                        command,
                        owner,
                        ports,
                    });
                } else {
                    running_jobs.push(RunningJobView {
                        id,
                        owner,
                        command,
                        category,
                        running_secs: (now - started_at).max(0),
                    });
                }
            }
        }

        // Load open handoffs.
        let mut open_handoffs = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, from_client, title, created_at
                     FROM handoffs
                     WHERE workspace_id = ?1 AND status = 'open'
                     ORDER BY created_at DESC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![&workspace.id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(map_sql_err)?;
            for row in rows {
                let (id, from_client, title, created_at) = row.map_err(map_sql_err)?;
                open_handoffs.push(OpenHandoffSummary {
                    id,
                    from_client,
                    title,
                    created_secs_ago: (now - created_at).max(0),
                });
            }
        }

        // Load recent activity.
        let limit = i64::try_from(req.include_recent_activity.min(200)).unwrap_or(15);
        let mut recent_activity = Vec::new();
        if limit > 0 {
            let mut stmt = tx
                .prepare(
                    "SELECT id, workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at
                     FROM activity_log
                     WHERE workspace_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![&workspace.id, limit], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                })
                .map_err(map_sql_err)?;

            for row in rows {
                let (
                    id,
                    ws_id,
                    agent_id,
                    client_name,
                    event_type_str,
                    paths_json,
                    summary,
                    created_at,
                ) = row.map_err(map_sql_err)?;
                let paths: Vec<String> = paths_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                recent_activity.push(ActivityEvent {
                    id,
                    workspace_id: ws_id,
                    agent_id,
                    client_name,
                    event_type: EventType::from_db(&event_type_str).unwrap_or(EventType::Note),
                    paths,
                    summary,
                    created_at,
                });
            }
        }

        let heavy_slots_used = u32::try_from(running_jobs.len()).unwrap_or(u32::MAX);
        let resources = ResourceSnapshot {
            heavy_slots_used,
            heavy_slots_max: config.resources.max_heavy_slots,
            can_run_heavy_job: heavy_slots_used < config.resources.max_heavy_slots,
            ..ResourceSnapshot::default()
        };

        tx.commit().map_err(map_sql_err)?;

        Ok(WorkspaceStatusResult {
            workspace_id: workspace.id,
            workspace_root: workspace.root_path,
            agents,
            active_leases,
            resources,
            running_jobs,
            active_services,
            open_handoffs,
            recent_activity,
            warnings: Vec::new(),
        })
    }

    /// Lists active leases for one workspace or across all workspaces.
    pub fn list_leases(&mut self, req: &ListLeasesParams) -> Result<LeaseListResult> {
        self.list_leases_at(req, now_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::list_leases`].
    pub fn list_leases_at(&mut self, req: &ListLeasesParams, now: i64) -> Result<LeaseListResult> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        tx.execute(
            "DELETE FROM file_leases WHERE expires_at <= ?1",
            params![now],
        )
        .map_err(map_sql_err)?;

        let leases = if let Some(ws_path) = req.workspace_path.as_deref() {
            let root = canonicalize_workspace_root(Path::new(ws_path))?;
            let root_str = root.to_string_lossy().to_string();
            let ws_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM workspaces WHERE root_path = ?1",
                    params![root_str],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;

            match ws_id {
                Some(id) => load_active_leases_tx(&tx, &id, now)?
                    .into_iter()
                    .map(|l| LeaseView {
                        id: l.id,
                        path_pattern: l.path_pattern,
                        owner: l.owner_display_name,
                        agent_id: l.agent_id,
                        mode: l.mode,
                        intent: l.intent,
                        expires_in_secs: (l.expires_at - now).max(0),
                    })
                    .collect(),
                None => Vec::new(),
            }
        } else {
            let mut stmt = tx
                .prepare(
                    "SELECT l.id, l.path_pattern, a.display_name, l.agent_id, l.mode, l.intent, l.expires_at
                     FROM file_leases l
                     JOIN agents a ON a.id = l.agent_id
                     WHERE l.expires_at > ?1
                     ORDER BY l.acquired_at ASC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![now], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                })
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            for row in rows {
                let (id, path_pattern, owner, agent_id, mode_str, intent, expires_at) =
                    row.map_err(map_sql_err)?;
                out.push(LeaseView {
                    id,
                    path_pattern,
                    owner,
                    agent_id,
                    mode: LeaseMode::from_db(&mode_str).unwrap_or(LeaseMode::Exclusive),
                    intent,
                    expires_in_secs: (expires_at - now).max(0),
                });
            }
            out
        };

        tx.commit().map_err(map_sql_err)?;
        Ok(LeaseListResult { leases })
    }

    /// Manually force-unlocks leases (human override via `sema lease unlock`).
    pub fn unlock_lease(&mut self, req: &UnlockLeaseParams) -> Result<UnlockLeaseResult> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let unlocked_count = if let Some(lease_id) = req.lease_id.as_deref() {
            tx.execute("DELETE FROM file_leases WHERE id = ?1", params![lease_id])
                .map_err(map_sql_err)?
        } else if let Some(pattern) = req.path_pattern.as_deref() {
            let norm = normalize_pattern(pattern)?;
            if let Some(ws_path) = req.workspace_path.as_deref() {
                let root = canonicalize_workspace_root(Path::new(ws_path))?;
                let root_str = root.to_string_lossy().to_string();
                tx.execute(
                    "DELETE FROM file_leases
                     WHERE path_pattern = ?1
                       AND workspace_id IN (SELECT id FROM workspaces WHERE root_path = ?2)",
                    params![norm, root_str],
                )
                .map_err(map_sql_err)?
            } else {
                tx.execute(
                    "DELETE FROM file_leases WHERE path_pattern = ?1",
                    params![norm],
                )
                .map_err(map_sql_err)?
            }
        } else if req.force_all {
            if let Some(ws_path) = req.workspace_path.as_deref() {
                let root = canonicalize_workspace_root(Path::new(ws_path))?;
                let root_str = root.to_string_lossy().to_string();
                tx.execute(
                    "DELETE FROM file_leases
                     WHERE workspace_id IN (SELECT id FROM workspaces WHERE root_path = ?1)",
                    params![root_str],
                )
                .map_err(map_sql_err)?
            } else {
                tx.execute("DELETE FROM file_leases", [])
                    .map_err(map_sql_err)?
            }
        } else {
            return Err(SemaError::Protocol(
                "specify a lease_id, path_pattern, or force_all=true to unlock leases".to_string(),
            ));
        };

        tx.commit().map_err(map_sql_err)?;
        Ok(UnlockLeaseResult { unlocked_count })
    }

    /// Reaps expired leases and disconnects agents whose OS process died or heartbeat went stale.
    pub fn reap_expired<F>(
        &mut self,
        now: i64,
        agent_stale_secs: u64,
        mut is_pid_alive: F,
    ) -> Result<ReapReport>
    where
        F: FnMut(u32) -> bool,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let expired_leases = tx
            .execute(
                "DELETE FROM file_leases WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(map_sql_err)?;

        let mut candidates = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, workspace_id, display_name, pid, last_heartbeat
                     FROM agents
                     WHERE status != 'disconnected'",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })
                .map_err(map_sql_err)?;
            for row in rows {
                candidates.push(row.map_err(map_sql_err)?);
            }
        }

        let stale_limit = i64::try_from(agent_stale_secs).unwrap_or(600);
        let mut disconnected_agents = 0usize;
        let mut released_dead_agent_leases = 0usize;

        for (agent_id, workspace_id, display_name, pid_opt, last_hb) in candidates {
            let pid_dead = pid_opt
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(|pid| !is_pid_alive(pid));
            let heartbeat_stale = now.saturating_sub(last_hb) > stale_limit;

            if pid_dead || heartbeat_stale {
                let paths = collect_agent_lease_paths_tx(&tx, &agent_id)?;
                let released = tx
                    .execute(
                        "DELETE FROM file_leases WHERE agent_id = ?1",
                        params![&agent_id],
                    )
                    .map_err(map_sql_err)?;
                tx.execute(
                    "UPDATE agents SET status = 'disconnected' WHERE id = ?1",
                    params![&agent_id],
                )
                .map_err(map_sql_err)?;

                disconnected_agents += 1;
                released_dead_agent_leases += released;

                if !paths.is_empty() {
                    let reason = if pid_dead {
                        "Agent process exited unexpectedly; leases reaped automatically"
                    } else {
                        "Agent heartbeat timed out; leases reaped automatically"
                    };
                    let paths_json = serde_json::to_string(&paths)?;
                    tx.execute(
                        "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            &workspace_id,
                            &agent_id,
                            &display_name,
                            EventType::Release.as_str(),
                            paths_json,
                            reason,
                            now
                        ],
                    )
                    .map_err(map_sql_err)?;
                }
            }
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(ReapReport {
            expired_leases,
            disconnected_agents,
            released_dead_agent_leases,
        })
    }

    /// Records a newly granted heavy job as `running` in SQLite and logs `job_start`.
    pub fn record_heavy_job_running(
        &mut self,
        req: &AcquireJobSlotParams,
        now: i64,
    ) -> Result<String> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let ws_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let ws = ensure_workspace_tx(&tx, &root_str, &ws_name, now)?;

        let owner_name = match req.agent_id.as_deref() {
            Some(aid) => tx
                .query_row(
                    "SELECT display_name FROM agents WHERE id = ?1",
                    params![aid],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or_else(|| "cli".to_string()),
            None => "cli".to_string(),
        };

        let job_id = format!("job_{}", Uuid::now_v7());
        tx.execute(
            "INSERT INTO heavy_jobs
             (id, workspace_id, agent_id, command, category, pid, pgid, status, cpu_weight, ports_json, queued_at, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', 1, '[]', ?8, ?8)",
            params![
                &job_id,
                &ws.id,
                &req.agent_id,
                &req.command,
                req.category.as_str(),
                req.pid.map(i64::from),
                req.pgid.map(i64::from),
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?6)",
            params![
                &ws.id,
                &req.agent_id,
                &owner_name,
                EventType::JobStart.as_str(),
                format!("Started {}: {}", req.category.as_str(), req.command),
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;
        Ok(job_id)
    }

    /// Marks a heavy job as `completed`, `failed`, or `cancelled` and logs `job_end`.
    pub fn finish_heavy_job(
        &mut self,
        job_id: &str,
        exit_code: Option<i32>,
        cancelled: bool,
        now: i64,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let meta: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT workspace_id, agent_id, command FROM heavy_jobs WHERE id = ?1 AND status = 'running'",
                params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sql_err)?;

        let Some((workspace_id, agent_id, command)) = meta else {
            return Ok(false);
        };

        let status = if cancelled {
            "cancelled"
        } else if exit_code.is_some_and(|c| c != 0) {
            "failed"
        } else {
            "completed"
        };

        tx.execute(
            "UPDATE heavy_jobs SET status = ?1, finished_at = ?2, exit_code = ?3 WHERE id = ?4",
            params![status, now, exit_code, job_id],
        )
        .map_err(map_sql_err)?;

        let owner_name = match agent_id.as_deref() {
            Some(aid) => tx
                .query_row(
                    "SELECT display_name FROM agents WHERE id = ?1",
                    params![aid],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or_else(|| "cli".to_string()),
            None => "cli".to_string(),
        };

        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?6)",
            params![
                &workspace_id,
                agent_id,
                &owner_name,
                EventType::JobEnd.as_str(),
                format!("Finished ({status}): {command}"),
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;
        Ok(true)
    }

    /// Lists all currently running non-dev-server heavy jobs across the machine.
    pub fn list_running_heavy_jobs(&mut self, now: i64) -> Result<Vec<BlockingJobView>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT COALESCE(a.display_name, 'cli'), j.command, COALESCE(j.started_at, j.queued_at)
                 FROM heavy_jobs j
                 LEFT JOIN agents a ON a.id = j.agent_id
                 WHERE j.status = 'running' AND j.category != 'dev_server'
                 ORDER BY j.started_at ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (owner, command, started_at) = row.map_err(map_sql_err)?;
            out.push(BlockingJobView {
                owner,
                command,
                running_secs: (now - started_at).max(0),
            });
        }
        Ok(out)
    }

    /// Registers a long-running background service (e.g., dev server) and checks localhost port conflicts.
    pub fn register_service(
        &mut self,
        req: &RegisterServiceParams,
        now: i64,
    ) -> Result<RegisterServiceResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let ws_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let ws = ensure_workspace_tx(&tx, &root_str, &ws_name, now)?;

        // Check existing running services across all workspaces for localhost port collisions.
        let mut port_conflicts = Vec::new();
        if !req.ports.is_empty() {
            let mut stmt = tx
                .prepare(
                    "SELECT j.id, COALESCE(a.display_name, 'cli'), j.command, j.ports_json
                     FROM heavy_jobs j
                     LEFT JOIN agents a ON a.id = j.agent_id
                     WHERE j.status = 'running' AND j.category = 'dev_server'",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(map_sql_err)?;

            for row in rows {
                let (svc_id, owner, command, ports_json) = row.map_err(map_sql_err)?;
                let existing_ports: Vec<u16> = ports_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                for &port in &req.ports {
                    if existing_ports.contains(&port) {
                        port_conflicts.push(PortConflictView {
                            port,
                            owner: owner.clone(),
                            command: command.clone(),
                            service_id: svc_id.clone(),
                        });
                    }
                }
            }
        }

        let owner_name = match req.agent_id.as_deref() {
            Some(aid) => tx
                .query_row(
                    "SELECT display_name FROM agents WHERE id = ?1",
                    params![aid],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or_else(|| "cli".to_string()),
            None => "cli".to_string(),
        };

        let service_id = format!("svc_{}", Uuid::now_v7());
        let ports_json = serde_json::to_string(&req.ports)?;
        tx.execute(
            "INSERT INTO heavy_jobs
             (id, workspace_id, agent_id, command, category, pid, pgid, status, cpu_weight, ports_json, queued_at, started_at)
             VALUES (?1, ?2, ?3, ?4, 'dev_server', ?5, NULL, 'running', 0, ?6, ?7, ?7)",
            params![
                &service_id,
                &ws.id,
                &req.agent_id,
                &req.command,
                req.pid.map(i64::from),
                &ports_json,
                now
            ],
        )
        .map_err(map_sql_err)?;

        let summary = match req.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(note) => format!(
                "Started service '{}' on {:?} ({note})",
                req.command, req.ports
            ),
            None => format!("Started service '{}' on {:?}", req.command, req.ports),
        };
        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?6)",
            params![
                &ws.id,
                &req.agent_id,
                &owner_name,
                EventType::JobStart.as_str(),
                summary,
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;
        Ok(RegisterServiceResult {
            service_id,
            ports: req.ports.clone(),
            port_conflicts,
        })
    }

    /// Marks a registered background service as stopped.
    pub fn stop_service(&mut self, req: &StopServiceParams, now: i64) -> Result<StopServiceResult> {
        let stopped = self.finish_heavy_job(&req.service_id, Some(0), false, now)?;
        Ok(StopServiceResult { stopped })
    }

    /// Reaps running heavy jobs and services whose OS PID is no longer alive.
    /// Returns the IDs of reaped non-dev-server heavy jobs so the semaphore can release their slots.
    pub fn reap_dead_jobs<F>(&mut self, now: i64, mut is_pid_alive: F) -> Result<Vec<String>>
    where
        F: FnMut(u32) -> bool,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let mut candidates = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, category, pid FROM heavy_jobs WHERE status = 'running' AND pid IS NOT NULL",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(map_sql_err)?;
            for row in rows {
                candidates.push(row.map_err(map_sql_err)?);
            }
        }

        let mut reaped_heavy_ids = Vec::new();
        for (job_id, category, pid_raw) in candidates {
            if let Ok(pid) = u32::try_from(pid_raw)
                && !is_pid_alive(pid)
            {
                tx.execute(
                    "UPDATE heavy_jobs SET status = 'cancelled', finished_at = ?1 WHERE id = ?2",
                    params![now, &job_id],
                )
                .map_err(map_sql_err)?;
                if category != "dev_server" {
                    reaped_heavy_ids.push(job_id);
                }
            }
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(reaped_heavy_ids)
    }

    /// Returns all known workspace root paths for filesystem watching and rogue process scanning.
    pub fn list_workspace_roots(&mut self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT root_path FROM workspaces ORDER BY created_at ASC")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(map_sql_err)?;
        let mut roots = Vec::new();
        for row in rows {
            roots.push(row.map_err(map_sql_err)?);
        }
        Ok(roots)
    }

    /// Returns PIDs of currently running managed jobs/services so rogue process detection ignores them.
    pub fn list_tracked_job_pids(&mut self) -> Result<Vec<u32>> {
        let mut stmt = self
            .conn
            .prepare("SELECT pid FROM heavy_jobs WHERE status = 'running' AND pid IS NOT NULL")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(map_sql_err)?;
        let mut pids = Vec::new();
        for row in rows {
            if let Ok(pid) = u32::try_from(row.map_err(map_sql_err)?) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    /// Checks whether an externally modified file collides with any active exclusive lease in
    /// `workspace_root`. Logs a `conflict` event and returns `(agent_id, warning_banner)` pairs.
    pub fn record_external_conflict_if_leased(
        &mut self,
        workspace_root: &str,
        rel_path: &str,
        now: i64,
    ) -> Result<Vec<(String, String)>> {
        let Ok(norm_path) = normalize_pattern(rel_path) else {
            return Ok(Vec::new());
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let ws_id: Option<String> = tx
            .query_row(
                "SELECT id FROM workspaces WHERE root_path = ?1",
                params![workspace_root],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        let Some(ws_id) = ws_id else {
            return Ok(Vec::new());
        };

        let active_leases = load_active_leases_tx(&tx, &ws_id, now)?;
        let mut warnings = Vec::new();
        let probe = LeaseSpec {
            agent_id: "__fs_watcher__",
            worktree_path: None,
            mode: LeaseMode::Exclusive,
            pattern: &norm_path,
        };

        for lease in active_leases {
            if lease.mode != LeaseMode::Exclusive {
                continue;
            }
            let held = LeaseSpec {
                agent_id: &lease.agent_id,
                worktree_path: lease.worktree_path.as_deref(),
                mode: lease.mode,
                pattern: &lease.path_pattern,
            };
            if leases_conflict(&probe, &held)? {
                let banner = format!(
                    "WARNING: {norm_path} was modified externally while leased by {} ({}) — re-read before overwriting",
                    lease.owner_display_name, lease.path_pattern
                );
                let paths_json = serde_json::to_string(&[&norm_path])?;
                tx.execute(
                    "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
                     VALUES (?1, NULL, 'fs-watcher', ?2, ?3, ?4, ?5)",
                    params![
                        &ws_id,
                        EventType::Conflict.as_str(),
                        paths_json,
                        &banner,
                        now
                    ],
                )
                .map_err(map_sql_err)?;
                warnings.push((lease.agent_id, banner));
            }
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(warnings)
    }

    /// Creates a Git-enriched handoff snapshot, optionally releases caller's leases, and exports
    /// `.sema/handoffs/latest.md`.
    pub fn create_handoff(
        &mut self,
        req: &CreateHandoffParams,
        now: i64,
    ) -> Result<CreateHandoffResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let ws_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());

        let git_ctx = inspect_git_context(&root_path);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let ws = ensure_workspace_tx(&tx, &root_str, &ws_name, now)?;

        let (from_client, agent_leases) = match req.agent_id.as_deref() {
            Some(aid) => {
                let disp = tx
                    .query_row(
                        "SELECT display_name FROM agents WHERE id = ?1",
                        params![aid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(map_sql_err)?
                    .unwrap_or_else(|| req.from_client.clone());
                let leases = collect_agent_lease_paths_tx(&tx, aid)?;
                (disp, leases)
            }
            None => (req.from_client.clone(), Vec::new()),
        };

        // Merge explicit touched files + git dirty files + agent's active leased paths (deduped).
        let mut touched_files = Vec::new();
        let mut seen = HashSet::new();
        for f in req
            .touched_files
            .iter()
            .chain(git_ctx.dirty_files.iter())
            .chain(agent_leases.iter())
        {
            if let Ok(norm) = normalize_workspace_relative(f, &root_path)
                && seen.insert(norm.clone())
            {
                touched_files.push(norm);
            }
        }

        let handoff_id = format!("ho_{}", Uuid::now_v7());
        let touched_json = serde_json::to_string(&touched_files)?;
        let completed_json = serde_json::to_string(&req.completed)?;
        let remaining_json = serde_json::to_string(&req.remaining)?;
        let blockers_json = serde_json::to_string(&req.blockers)?;

        tx.execute(
            "INSERT INTO handoffs
             (id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
              git_branch, git_commit, touched_files, completed_json, remaining_json, blockers_json,
              resume_prompt, status, picked_up_by, created_at, picked_up_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'open', NULL, ?15, NULL)",
            params![
                &handoff_id,
                &ws.id,
                &req.agent_id,
                &from_client,
                &req.to_client_hint,
                &req.title,
                &req.goal,
                &git_ctx.branch,
                &git_ctx.commit,
                &touched_json,
                &completed_json,
                &remaining_json,
                &blockers_json,
                &req.resume_prompt,
                now
            ],
        )
        .map_err(map_sql_err)?;

        if req.release_my_leases
            && let Some(aid) = req.agent_id.as_deref()
        {
            tx.execute(
                "DELETE FROM file_leases WHERE workspace_id = ?1 AND agent_id = ?2",
                params![&ws.id, aid],
            )
            .map_err(map_sql_err)?;
        }

        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &ws.id,
                &req.agent_id,
                &from_client,
                EventType::Handoff.as_str(),
                &touched_json,
                format!("Created handoff '{}': {}", req.title, handoff_id),
                now
            ],
        )
        .map_err(map_sql_err)?;

        let active_services = load_active_services_tx(&tx, &ws.id)?;
        tx.commit().map_err(map_sql_err)?;

        let handoff = Handoff {
            id: handoff_id.clone(),
            workspace_id: ws.id,
            from_agent_id: req.agent_id.clone(),
            from_client,
            to_client_hint: req.to_client_hint.clone(),
            title: req.title.clone(),
            goal: req.goal.clone(),
            git_branch: git_ctx.branch.clone(),
            git_commit: git_ctx.commit.clone(),
            touched_files: touched_files.clone(),
            completed: req.completed.clone(),
            remaining: req.remaining.clone(),
            blockers: req.blockers.clone(),
            resume_prompt: req.resume_prompt.clone(),
            status: HandoffStatus::Open,
            picked_up_by: None,
            created_at: now,
            picked_up_at: None,
        };

        // Best-effort Markdown mirror to `.sema/handoffs/latest.md` + `<id>.md`.
        let md = render_handoff_markdown(&handoff, &active_services);
        let handoff_dir = root_path.join(".sema").join("handoffs");
        let latest_rel = ".sema/handoffs/latest.md".to_string();
        if std::fs::create_dir_all(&handoff_dir).is_ok() {
            let _ = std::fs::write(handoff_dir.join("latest.md"), &md);
            let _ = std::fs::write(handoff_dir.join(format!("{handoff_id}.md")), &md);
        }

        Ok(CreateHandoffResult {
            handoff_id,
            markdown_path: latest_rel,
            git_branch: git_ctx.branch,
            git_commit: git_ctx.commit,
            touched_files,
        })
    }

    /// Picks up the latest open (or specific) handoff, marks it `picked_up`, and optionally
    /// claims non-conflicting touched files automatically.
    pub fn pickup_handoff(
        &mut self,
        req: &PickupHandoffParams,
        now: i64,
    ) -> Result<PickupHandoffResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let config = SemaConfig::load_for_workspace(&root_path)?;
        let git_ctx = inspect_git_context(&root_path);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let ws_id: String = tx
            .query_row(
                "SELECT id FROM workspaces WHERE root_path = ?1",
                params![&root_str],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "handoff",
                id: req
                    .handoff_id
                    .clone()
                    .unwrap_or_else(|| "latest".to_string()),
            })?;

        let mut handoff = load_handoff_tx(&tx, &ws_id, req.handoff_id.as_deref(), true)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "handoff",
                id: req
                    .handoff_id
                    .clone()
                    .unwrap_or_else(|| "latest open".to_string()),
            })?;

        let (picker_name, picker_worktree) = match req.agent_id.as_deref() {
            Some(aid) => tx
                .query_row(
                    "SELECT display_name, worktree_path FROM agents WHERE id = ?1",
                    params![aid],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or_else(|| ("cli".to_string(), None)),
            None => ("cli".to_string(), None),
        };

        tx.execute(
            "UPDATE handoffs SET status = 'picked_up', picked_up_by = ?1, picked_up_at = ?2 WHERE id = ?3",
            params![&picker_name, now, &handoff.id],
        )
        .map_err(map_sql_err)?;
        handoff.status = HandoffStatus::PickedUp;
        handoff.picked_up_by = Some(picker_name.clone());
        handoff.picked_up_at = Some(now);

        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &ws_id,
                &req.agent_id,
                &picker_name,
                EventType::Handoff.as_str(),
                serde_json::to_string(&handoff.touched_files)?,
                format!("Picked up handoff '{}': {}", handoff.title, handoff.id),
                now
            ],
        )
        .map_err(map_sql_err)?;

        // Auto-claim non-conflicting touched files if requested and caller is a registered agent.
        let mut claimed_files = Vec::new();
        let mut claim_conflicts = Vec::new();
        if req.auto_claim_files
            && let Some(aid) = req.agent_id.as_deref()
            && !handoff.touched_files.is_empty()
        {
            tx.execute(
                "DELETE FROM file_leases WHERE workspace_id = ?1 AND expires_at <= ?2",
                params![&ws_id, now],
            )
            .map_err(map_sql_err)?;

            let active_leases = load_active_leases_tx(&tx, &ws_id, now)?;
            let expires_at =
                now.saturating_add(i64::try_from(config.leases.default_ttl_secs).unwrap_or(300));

            for path in &handoff.touched_files {
                let req_spec = LeaseSpec {
                    agent_id: aid,
                    worktree_path: picker_worktree.as_deref(),
                    mode: LeaseMode::Exclusive,
                    pattern: path,
                };
                let mut blocked = false;
                for lease in &active_leases {
                    let held_spec = LeaseSpec {
                        agent_id: &lease.agent_id,
                        worktree_path: lease.worktree_path.as_deref(),
                        mode: lease.mode,
                        pattern: &lease.path_pattern,
                    };
                    if leases_conflict(&req_spec, &held_spec)? {
                        claim_conflicts.push(LeaseConflict {
                            requested_path: path.clone(),
                            held_by: lease.owner_display_name.clone(),
                            held_pattern: lease.path_pattern.clone(),
                            mode: lease.mode,
                            intent: lease.intent.clone(),
                            expires_in_secs: (lease.expires_at - now).max(0),
                        });
                        blocked = true;
                    }
                }
                if !blocked {
                    let existing_own: Option<String> = tx
                        .query_row(
                            "SELECT id FROM file_leases WHERE workspace_id = ?1 AND agent_id = ?2 AND path_pattern = ?3",
                            params![&ws_id, aid, path],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(map_sql_err)?;
                    if let Some(lid) = existing_own {
                        tx.execute(
                            "UPDATE file_leases SET expires_at = ?1 WHERE id = ?2",
                            params![expires_at, lid],
                        )
                        .map_err(map_sql_err)?;
                    } else {
                        let lid = format!("ls_{}", Uuid::now_v7());
                        tx.execute(
                            "INSERT INTO file_leases
                             (id, workspace_id, agent_id, path_pattern, mode, intent, acquired_at, expires_at)
                             VALUES (?1, ?2, ?3, ?4, 'exclusive', ?5, ?6, ?7)",
                            params![
                                &lid,
                                &ws_id,
                                aid,
                                path,
                                format!("Handoff: {}", handoff.title),
                                now,
                                expires_at
                            ],
                        )
                        .map_err(map_sql_err)?;
                    }
                    claimed_files.push(path.clone());
                }
            }
        }

        let active_services = load_active_services_tx(&tx, &ws_id)?;
        let active_peers = load_active_agents_tx(&tx, &ws_id, now)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(PickupHandoffResult {
            handoff,
            git_status_short: git_ctx.status_short,
            active_peers,
            active_services,
            claimed_files,
            claim_conflicts,
        })
    }

    /// Lists handoffs for a workspace (only open by default, or all when `include_all = true`).
    pub fn list_handoffs(&mut self, req: &ListHandoffsParams) -> Result<ListHandoffsResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();

        let ws_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM workspaces WHERE root_path = ?1",
                params![&root_str],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        let Some(ws_id) = ws_id else {
            return Ok(ListHandoffsResult {
                handoffs: Vec::new(),
            });
        };

        let sql = if req.include_all {
            "SELECT id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
                    git_branch, git_commit, touched_files, completed_json, remaining_json,
                    blockers_json, resume_prompt, status, picked_up_by, created_at, picked_up_at
             FROM handoffs WHERE workspace_id = ?1 ORDER BY created_at DESC LIMIT 50"
        } else {
            "SELECT id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
                    git_branch, git_commit, touched_files, completed_json, remaining_json,
                    blockers_json, resume_prompt, status, picked_up_by, created_at, picked_up_at
             FROM handoffs WHERE workspace_id = ?1 AND status = 'open' ORDER BY created_at DESC LIMIT 50"
        };

        let mut stmt = self.conn.prepare(sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![&ws_id], parse_handoff_row)
            .map_err(map_sql_err)?;
        let mut handoffs = Vec::new();
        for row in rows {
            handoffs.push(row.map_err(map_sql_err)?);
        }

        Ok(ListHandoffsResult { handoffs })
    }

    /// Shows a specific handoff (or the latest open handoff) along with its rendered Markdown.
    pub fn show_handoff(&mut self, req: &ShowHandoffParams) -> Result<ShowHandoffResult> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sql_err)?;

        let ws_id: String = tx
            .query_row(
                "SELECT id FROM workspaces WHERE root_path = ?1",
                params![&root_str],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| SemaError::NotFound {
                entity: "handoff",
                id: req
                    .handoff_id
                    .clone()
                    .unwrap_or_else(|| "latest".to_string()),
            })?;

        let handoff =
            load_handoff_tx(&tx, &ws_id, req.handoff_id.as_deref(), false)?.ok_or_else(|| {
                SemaError::NotFound {
                    entity: "handoff",
                    id: req
                        .handoff_id
                        .clone()
                        .unwrap_or_else(|| "latest".to_string()),
                }
            })?;
        let active_services = load_active_services_tx(&tx, &ws_id)?;
        let markdown = render_handoff_markdown(&handoff, &active_services);
        tx.commit().map_err(map_sql_err)?;

        Ok(ShowHandoffResult { handoff, markdown })
    }

    /// Evaluates a fast pre-edit enforcement hook (`sema hook pre-edit`).
    pub fn check_edit_hook(&mut self, req: &CheckEditHookParams, now: i64) -> Result<HookDecision> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();

        let Ok(norm_path) = normalize_workspace_relative(&req.file_path, &root_path) else {
            // Outside workspace or non-project path -> do not block external files.
            return Ok(HookDecision {
                allowed: true,
                reason: None,
                message: None,
            });
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        let ws_id: Option<String> = tx
            .query_row(
                "SELECT id FROM workspaces WHERE root_path = ?1",
                params![&root_str],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        let Some(ws_id) = ws_id else {
            return Ok(HookDecision {
                allowed: true,
                reason: None,
                message: None,
            });
        };

        tx.execute(
            "DELETE FROM file_leases WHERE workspace_id = ?1 AND expires_at <= ?2",
            params![&ws_id, now],
        )
        .map_err(map_sql_err)?;

        let active_leases = load_active_leases_tx(&tx, &ws_id, now)?;
        let caller_id = req.agent_id.as_deref().unwrap_or("__hook_caller__");
        let caller_client = req
            .client_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let probe = LeaseSpec {
            agent_id: caller_id,
            worktree_path: req.worktree_path.as_deref(),
            mode: LeaseMode::Exclusive,
            pattern: &norm_path,
        };

        for lease in &active_leases {
            // If hook knows only display/client name and not agent_id, avoid blocking if exact owner matches.
            if req.agent_id.is_none()
                && let Some(client) = caller_client
                && lease.owner_display_name == client
            {
                continue;
            }
            let held = LeaseSpec {
                agent_id: &lease.agent_id,
                worktree_path: lease.worktree_path.as_deref(),
                mode: lease.mode,
                pattern: &lease.path_pattern,
            };
            if leases_conflict(&probe, &held)? {
                let remaining = (lease.expires_at - now).max(0);
                let msg = format!(
                    "[sema] BLOCKED: {norm_path} is currently leased by {} (\"{}\", expires in {remaining}s). Wait or work on another file.",
                    lease.owner_display_name, lease.intent
                );
                return Ok(HookDecision {
                    allowed: false,
                    reason: Some("file_leased".to_string()),
                    message: Some(msg),
                });
            }
        }

        // Optional auto-claim mode when a valid agent_id is supplied.
        if req.auto_claim
            && let Some(aid) = req.agent_id.as_deref()
        {
            let expires_at = now.saturating_add(120);
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM file_leases WHERE workspace_id = ?1 AND agent_id = ?2 AND path_pattern = ?3",
                    params![&ws_id, aid, &norm_path],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if let Some(lid) = existing {
                tx.execute(
                    "UPDATE file_leases SET expires_at = MAX(expires_at, ?1) WHERE id = ?2",
                    params![expires_at, lid],
                )
                .map_err(map_sql_err)?;
            } else {
                let lid = format!("ls_{}", Uuid::now_v7());
                tx.execute(
                    "INSERT INTO file_leases
                     (id, workspace_id, agent_id, path_pattern, mode, intent, acquired_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, 'exclusive', 'Auto-claimed by pre-edit hook', ?5, ?6)",
                    params![&lid, &ws_id, aid, &norm_path, now, expires_at],
                )
                .map_err(map_sql_err)?;
            }
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(HookDecision {
            allowed: true,
            reason: None,
            message: None,
        })
    }

    /// Records a file edit observed by `sema hook post-edit` in the shared activity feed.
    pub fn record_post_edit_hook(&mut self, req: &PostEditHookParams, now: i64) -> Result<()> {
        let root_path = canonicalize_workspace_root(Path::new(&req.workspace_path))?;
        let root_str = root_path.to_string_lossy().to_string();
        let ws_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| root_str.clone());

        let Ok(norm_path) = normalize_workspace_relative(&req.file_path, &root_path) else {
            return Ok(());
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let ws = ensure_workspace_tx(&tx, &root_str, &ws_name, now)?;
        let paths_json = serde_json::to_string(&[&norm_path])?;
        tx.execute(
            "INSERT INTO activity_log (workspace_id, agent_id, client_name, event_type, paths_json, summary, created_at)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6)",
            params![
                &ws.id,
                normalize_client_name(&req.client_name),
                EventType::EditSummary.as_str(),
                paths_json,
                format!("Edited {norm_path} (post-edit hook)"),
                now
            ],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }
}

fn load_active_services_tx(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
) -> Result<Vec<ActiveServiceView>> {
    let mut stmt = tx
        .prepare(
            "SELECT j.id, j.command, COALESCE(a.display_name, 'cli'), j.ports_json
             FROM heavy_jobs j
             LEFT JOIN agents a ON a.id = j.agent_id
             WHERE j.workspace_id = ?1 AND j.status = 'running' AND j.category = 'dev_server'
             ORDER BY j.started_at ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![workspace_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, command, owner, ports_json) = row.map_err(map_sql_err)?;
        let ports: Vec<u16> = ports_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        out.push(ActiveServiceView {
            id,
            command,
            owner,
            ports,
        });
    }
    Ok(out)
}

fn load_active_agents_tx(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
    now: i64,
) -> Result<Vec<AgentStatusView>> {
    let leases_raw = load_active_leases_tx(tx, workspace_id, now)?;
    let mut leases_by_agent: HashMap<String, Vec<String>> = HashMap::new();
    for lease in leases_raw {
        leases_by_agent
            .entry(lease.agent_id)
            .or_default()
            .push(lease.path_pattern);
    }

    let mut stmt = tx
        .prepare(
            "SELECT id, display_name, client_name, current_task, worktree_path, status, last_heartbeat
             FROM agents
             WHERE workspace_id = ?1 AND status != 'disconnected'
             ORDER BY registered_at ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![workspace_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, display_name, client_name, task, worktree_path, status_str, last_hb) =
            row.map_err(map_sql_err)?;
        let leased_paths = leases_by_agent.remove(&id).unwrap_or_default();
        out.push(AgentStatusView {
            id,
            display_name,
            client_name,
            task,
            worktree_path,
            status: AgentStatus::from_db(&status_str).unwrap_or(AgentStatus::Active),
            leased_paths,
            last_seen_secs_ago: (now - last_hb).max(0),
        });
    }
    Ok(out)
}

fn load_handoff_tx(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
    handoff_id: Option<&str>,
    open_only_when_latest: bool,
) -> Result<Option<Handoff>> {
    if let Some(id) = handoff_id {
        return tx
            .query_row(
                "SELECT id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
                        git_branch, git_commit, touched_files, completed_json, remaining_json,
                        blockers_json, resume_prompt, status, picked_up_by, created_at, picked_up_at
                 FROM handoffs WHERE workspace_id = ?1 AND id = ?2",
                params![workspace_id, id],
                parse_handoff_row,
            )
            .optional()
            .map_err(map_sql_err);
    }

    let sql = if open_only_when_latest {
        "SELECT id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
                git_branch, git_commit, touched_files, completed_json, remaining_json,
                blockers_json, resume_prompt, status, picked_up_by, created_at, picked_up_at
         FROM handoffs WHERE workspace_id = ?1 AND status = 'open'
         ORDER BY created_at DESC LIMIT 1"
    } else {
        "SELECT id, workspace_id, from_agent_id, from_client, to_client_hint, title, goal,
                git_branch, git_commit, touched_files, completed_json, remaining_json,
                blockers_json, resume_prompt, status, picked_up_by, created_at, picked_up_at
         FROM handoffs WHERE workspace_id = ?1
         ORDER BY CASE WHEN status = 'open' THEN 0 ELSE 1 END, created_at DESC LIMIT 1"
    };

    tx.query_row(sql, params![workspace_id], parse_handoff_row)
        .optional()
        .map_err(map_sql_err)
}

fn parse_handoff_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Handoff> {
    let touched_json: String = row.get(9)?;
    let completed_json: String = row.get(10)?;
    let remaining_json: String = row.get(11)?;
    let blockers_json: String = row.get(12)?;
    let status_str: String = row.get(14)?;

    Ok(Handoff {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        from_agent_id: row.get(2)?,
        from_client: row.get(3)?,
        to_client_hint: row.get(4)?,
        title: row.get(5)?,
        goal: row.get(6)?,
        git_branch: row.get(7)?,
        git_commit: row.get(8)?,
        touched_files: serde_json::from_str(&touched_json).unwrap_or_default(),
        completed: serde_json::from_str(&completed_json).unwrap_or_default(),
        remaining: serde_json::from_str(&remaining_json).unwrap_or_default(),
        blockers: serde_json::from_str(&blockers_json).unwrap_or_default(),
        resume_prompt: row.get(13)?,
        status: HandoffStatus::from_db(&status_str).unwrap_or(HandoffStatus::Open),
        picked_up_by: row.get(15)?,
        created_at: row.get(16)?,
        picked_up_at: row.get(17)?,
    })
}

struct ActiveLeaseRow {
    id: String,
    agent_id: String,
    owner_display_name: String,
    worktree_path: Option<String>,
    path_pattern: String,
    mode: LeaseMode,
    intent: String,
    expires_at: i64,
}

fn load_active_leases_tx(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
    now: i64,
) -> Result<Vec<ActiveLeaseRow>> {
    let mut stmt = tx
        .prepare(
            "SELECT l.id, l.agent_id, a.display_name, a.worktree_path, l.path_pattern, l.mode, l.intent, l.expires_at
             FROM file_leases l
             JOIN agents a ON a.id = l.agent_id
             WHERE l.workspace_id = ?1 AND l.expires_at > ?2
             ORDER BY l.acquired_at ASC",
        )
        .map_err(map_sql_err)?;

    let rows = stmt
        .query_map(params![workspace_id, now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(map_sql_err)?;

    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            agent_id,
            owner_display_name,
            worktree_path,
            path_pattern,
            mode_str,
            intent,
            expires_at,
        ) = row.map_err(map_sql_err)?;
        out.push(ActiveLeaseRow {
            id,
            agent_id,
            owner_display_name,
            worktree_path,
            path_pattern,
            mode: LeaseMode::from_db(&mode_str).unwrap_or(LeaseMode::Exclusive),
            intent,
            expires_at,
        });
    }
    Ok(out)
}

fn collect_agent_lease_paths_tx(
    tx: &rusqlite::Transaction<'_>,
    agent_id: &str,
) -> Result<Vec<String>> {
    let mut stmt = tx
        .prepare("SELECT path_pattern FROM file_leases WHERE agent_id = ?1")
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![agent_id], |row| row.get::<_, String>(0))
        .map_err(map_sql_err)?;
    let mut paths = Vec::new();
    for row in rows {
        paths.push(row.map_err(map_sql_err)?);
    }
    Ok(paths)
}

fn ensure_workspace_tx(
    tx: &rusqlite::Transaction<'_>,
    root_path: &str,
    name: &str,
    now: i64,
) -> Result<Workspace> {
    let existing: Option<Workspace> = tx
        .query_row(
            "SELECT id, root_path, name, created_at FROM workspaces WHERE root_path = ?1",
            params![root_path],
            |row| {
                Ok(Workspace {
                    id: row.get(0)?,
                    root_path: row.get(1)?,
                    name: row.get(2)?,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(map_sql_err)?;

    if let Some(ws) = existing {
        return Ok(ws);
    }

    let id = format!("ws_{}", Uuid::now_v7());
    tx.execute(
        "INSERT INTO workspaces (id, root_path, name, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![&id, root_path, name, now],
    )
    .map_err(map_sql_err)?;

    Ok(Workspace {
        id,
        root_path: root_path.to_string(),
        name: name.to_string(),
        created_at: now,
    })
}

fn insert_new_agent_tx(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
    client_name: &str,
    req: &RegisterAgentParams,
    worktree_path: Option<&str>,
    now: i64,
) -> Result<(String, String)> {
    let existing_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM agents WHERE workspace_id = ?1 AND client_name = ?2",
            params![workspace_id, client_name],
            |row| row.get(0),
        )
        .map_err(map_sql_err)?;

    let display_name = format!("{client_name}#{}", existing_count + 1);
    let agent_id = Uuid::now_v7().to_string();

    tx.execute(
        "INSERT INTO agents
         (id, workspace_id, client_name, display_name, pid, current_task, worktree_path, status, last_heartbeat, registered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?8)",
        params![
            &agent_id,
            workspace_id,
            client_name,
            &display_name,
            req.pid.map(i64::from),
            req.task,
            worktree_path,
            now
        ],
    )
    .map_err(map_sql_err)?;

    Ok((agent_id, display_name))
}

fn normalize_client_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "custom".to_string()
    } else {
        trimmed.to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_workspace() -> Result<(tempfile::TempDir, String)> {
        let dir = tempfile::tempdir()?;
        let path = std::fs::canonicalize(dir.path())?
            .to_string_lossy()
            .to_string();
        Ok((dir, path))
    }

    #[test]
    fn atomic_claim_rejects_all_paths_on_partial_conflict() -> Result<()> {
        let (_dir, ws) = test_workspace()?;
        let mut store = SemaStore::open_in_memory()?;

        let a1 = store.register_agent_at(
            &RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: "antigravity".to_string(),
                task: Some("Refactor auth".to_string()),
                worktree_path: None,
                pid: Some(1001),
                agent_id: None,
            },
            1000,
        )?;
        let a2 = store.register_agent_at(
            &RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: "claude-code".to_string(),
                task: Some("Update routes".to_string()),
                worktree_path: None,
                pid: Some(1002),
                agent_id: None,
            },
            1000,
        )?;

        assert_eq!(a1.display_name, "antigravity#1");
        assert_eq!(a2.display_name, "claude-code#1");
        assert_eq!(a2.active_peers, 1);

        // Agent 1 claims `src/auth/**`
        let res1 = store.claim_files_at(
            &ClaimFilesParams {
                agent_id: a1.agent_id.clone(),
                workspace_path: ws.clone(),
                paths: vec!["src/auth/**".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Updating JWT".to_string(),
                ttl_secs: Some(300),
            },
            1000,
        )?;
        assert!(matches!(
            res1,
            ClaimFilesResult::Granted { granted: true, .. }
        ));

        // Agent 2 tries to claim a non-conflicting file + a conflicting file atomically.
        let res2 = store.claim_files_at(
            &ClaimFilesParams {
                agent_id: a2.agent_id.clone(),
                workspace_path: ws.clone(),
                paths: vec!["src/billing.rs".to_string(), "src/auth/jwt.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Wiring billing & auth".to_string(),
                ttl_secs: Some(300),
            },
            1005,
        )?;

        match res2 {
            ClaimFilesResult::Conflict {
                granted, conflicts, ..
            } => {
                assert!(!granted);
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].requested_path, "src/auth/jwt.rs");
                assert_eq!(conflicts[0].held_by, "antigravity#1");
                assert_eq!(conflicts[0].held_pattern, "src/auth/**");
                assert_eq!(conflicts[0].expires_in_secs, 295);
            }
            ClaimFilesResult::Granted { .. } => {
                return Err(SemaError::Protocol(
                    "expected conflict, got granted".to_string(),
                ));
            }
        }

        // Verify atomicity: `src/billing.rs` MUST NOT have been leased by Agent 2!
        let leases = store.list_leases_at(
            &ListLeasesParams {
                workspace_path: Some(ws),
            },
            1005,
        )?;
        assert_eq!(leases.leases.len(), 1);
        assert_eq!(leases.leases[0].path_pattern, "src/auth/**");
        Ok(())
    }

    #[test]
    fn ttl_expiration_and_dead_pid_reaping_unblock_peers() -> Result<()> {
        let (_dir, ws) = test_workspace()?;
        let mut store = SemaStore::open_in_memory()?;

        let a1 = store.register_agent_at(
            &RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: "cursor".to_string(),
                task: Some("Edit main".to_string()),
                worktree_path: None,
                pid: Some(4242),
                agent_id: None,
            },
            2000,
        )?;
        let a2 = store.register_agent_at(
            &RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: "codex".to_string(),
                task: Some("Wait for main".to_string()),
                worktree_path: None,
                pid: Some(4243),
                agent_id: None,
            },
            2000,
        )?;

        store.claim_files_at(
            &ClaimFilesParams {
                agent_id: a1.agent_id.clone(),
                workspace_path: ws.clone(),
                paths: vec!["src/main.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Refactor CLI".to_string(),
                ttl_secs: Some(60),
            },
            2000,
        )?;

        // Before expiry (t=2050), reaping with live PIDs keeps lease alive.
        let report_live = store.reap_expired(2050, 600, |_| true)?;
        assert_eq!(report_live.expired_leases, 0);
        assert_eq!(report_live.disconnected_agents, 0);

        // Simulate PID 4242 crashing at t=2055 (before TTL expires at 2060).
        let report_crash = store.reap_expired(2055, 600, |pid| pid != 4242)?;
        assert_eq!(report_crash.disconnected_agents, 1);
        assert_eq!(report_crash.released_dead_agent_leases, 1);

        // Agent 2 can now claim `src/main.rs` immediately!
        let res = store.claim_files_at(
            &ClaimFilesParams {
                agent_id: a2.agent_id,
                workspace_path: ws.clone(),
                paths: vec!["src/main.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Take over CLI".to_string(),
                ttl_secs: Some(30),
            },
            2056,
        )?;
        assert!(matches!(
            res,
            ClaimFilesResult::Granted { granted: true, .. }
        ));

        // Advance past Agent 2's TTL (2056 + 30 = 2086 -> t=2090) and verify TTL reaper clears it.
        let report_ttl = store.reap_expired(2090, 600, |_| true)?;
        assert_eq!(report_ttl.expired_leases, 1);
        let status = store.workspace_status_at(
            &WorkspaceStatusParams {
                workspace_path: ws,
                include_recent_activity: 10,
                agent_id: None,
            },
            2090,
        )?;
        assert!(status.active_leases.is_empty());
        assert_eq!(status.agents.len(), 1); // Only codex#1 remains active
        Ok(())
    }

    #[test]
    fn release_files_and_log_note_populate_activity_feed() -> Result<()> {
        let (_dir, ws) = test_workspace()?;
        let mut store = SemaStore::open_in_memory()?;

        let a1 = store.register_agent_at(
            &RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: "antigravity".to_string(),
                task: None,
                worktree_path: None,
                pid: None,
                agent_id: None,
            },
            3000,
        )?;

        store.claim_files_at(
            &ClaimFilesParams {
                agent_id: a1.agent_id.clone(),
                workspace_path: ws.clone(),
                paths: vec!["src/lib.rs".to_string(), "src/error.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Adding SemaError".to_string(),
                ttl_secs: Some(120),
            },
            3000,
        )?;

        let rel = store.release_files_at(
            &ReleaseFilesParams {
                agent_id: a1.agent_id.clone(),
                workspace_path: ws.clone(),
                paths: vec!["src/lib.rs".to_string()],
                release_all: false,
                summary: Some("Exported SemaError from lib.rs".to_string()),
            },
            3010,
        )?;
        assert_eq!(rel.released_count, 1);
        assert!(rel.logged);

        let note = store.log_note_at(
            &LogNoteParams {
                agent_id: a1.agent_id,
                workspace_path: ws.clone(),
                summary: "SQLite WAL enabled".to_string(),
                paths: vec!["crates/sema-store/src/lib.rs".to_string()],
            },
            3020,
        )?;
        assert!(note.logged);

        let status = store.workspace_status_at(
            &WorkspaceStatusParams {
                workspace_path: ws,
                include_recent_activity: 10,
                agent_id: None,
            },
            3025,
        )?;
        assert_eq!(status.active_leases.len(), 1);
        assert_eq!(status.active_leases[0].path_pattern, "src/error.rs");
        assert_eq!(status.recent_activity.len(), 3);
        assert_eq!(status.recent_activity[0].event_type, EventType::Note);
        assert_eq!(status.recent_activity[1].event_type, EventType::EditSummary);
        assert_eq!(status.recent_activity[2].event_type, EventType::Claim);
        Ok(())
    }
}
