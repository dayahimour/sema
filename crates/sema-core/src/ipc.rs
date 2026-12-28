use serde::{Deserialize, Serialize};

use crate::model::{ActivityEvent, AgentStatus, LeaseConflict, LeaseMode, ResourceSnapshot};

/// IPC request envelope sent from CLI / MCP bridge / hooks to `sema-daemon`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Shutdown,
    RegisterAgent(RegisterAgentParams),
    WorkspaceStatus(WorkspaceStatusParams),
    ClaimFiles(ClaimFilesParams),
    ReleaseFiles(ReleaseFilesParams),
    LogNote(LogNoteParams),
    ListLeases(ListLeasesParams),
    UnlockLease(UnlockLeaseParams),
    Heartbeat { agent_id: String },
    DisconnectAgent { agent_id: String },
}

/// IPC response envelope returned by `sema-daemon`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok { payload: IpcPayload },
    Err { code: String, message: String },
}

/// Typed payload variants inside `IpcResponse::Ok`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum IpcPayload {
    Pong {
        version: String,
        pid: u32,
        uptime_secs: u64,
    },
    Ack,
    RegisterAgent(RegisterAgentResult),
    WorkspaceStatus(WorkspaceStatusResult),
    ClaimFiles(ClaimFilesResult),
    ReleaseFiles(ReleaseFilesResult),
    LogNote(LogNoteResult),
    LeaseList(LeaseListResult),
    UnlockLease(UnlockLeaseResult),
}

// --- Request & Response DTOs aligned with docs/MCP_SPEC.md ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterAgentParams {
    pub workspace_path: String,
    pub client_name: String,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Existing agent ID when updating task/heartbeat for an active session.
    #[serde(default)]
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterAgentResult {
    pub agent_id: String,
    pub display_name: String,
    pub workspace_id: String,
    pub active_peers: usize,
    pub open_handoffs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusParams {
    pub workspace_path: String,
    #[serde(default = "default_recent_activity")]
    pub include_recent_activity: usize,
    #[serde(default)]
    pub agent_id: Option<String>,
}

const fn default_recent_activity() -> usize {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStatusView {
    pub id: String,
    pub display_name: String,
    pub client_name: String,
    pub task: Option<String>,
    pub worktree_path: Option<String>,
    pub status: AgentStatus,
    pub leased_paths: Vec<String>,
    pub last_seen_secs_ago: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseView {
    pub id: String,
    pub path_pattern: String,
    pub owner: String,
    pub agent_id: String,
    pub mode: LeaseMode,
    pub intent: String,
    pub expires_in_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningJobView {
    pub id: String,
    pub owner: String,
    pub command: String,
    pub category: String,
    pub running_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveServiceView {
    pub id: String,
    pub command: String,
    pub owner: String,
    pub ports: Vec<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenHandoffSummary {
    pub id: String,
    pub from_client: String,
    pub title: String,
    pub created_secs_ago: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusResult {
    pub workspace_id: String,
    pub workspace_root: String,
    pub agents: Vec<AgentStatusView>,
    pub active_leases: Vec<LeaseView>,
    pub resources: ResourceSnapshot,
    pub running_jobs: Vec<RunningJobView>,
    pub active_services: Vec<ActiveServiceView>,
    pub open_handoffs: Vec<OpenHandoffSummary>,
    pub recent_activity: Vec<ActivityEvent>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimFilesParams {
    pub agent_id: String,
    pub workspace_path: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub mode: LeaseMode,
    pub intent: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClaimFilesResult {
    Granted {
        granted: bool,
        lease_ids: Vec<String>,
        expires_in_secs: u64,
    },
    Conflict {
        granted: bool,
        conflicts: Vec<LeaseConflict>,
        advice: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseFilesParams {
    pub agent_id: String,
    pub workspace_path: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub release_all: bool,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseFilesResult {
    pub released_count: usize,
    pub logged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogNoteParams {
    pub agent_id: String,
    pub workspace_path: String,
    pub summary: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogNoteResult {
    pub event_id: i64,
    pub logged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListLeasesParams {
    #[serde(default)]
    pub workspace_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseListResult {
    pub leases: Vec<LeaseView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlockLeaseParams {
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub path_pattern: Option<String>,
    #[serde(default)]
    pub force_all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlockLeaseResult {
    pub unlocked_count: usize,
}
