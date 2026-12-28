use serde::{Deserialize, Serialize};

/// Canonicalized workspace (git root or project directory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub root_path: String,
    pub name: String,
    pub created_at: i64,
}

/// Lifecycle state of a registered agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Active,
    Idle,
    Blocked,
    Disconnected,
}

impl AgentStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Blocked => "blocked",
            Self::Disconnected => "disconnected",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "idle" => Some(Self::Idle),
            "blocked" => Some(Self::Blocked),
            "disconnected" => Some(Self::Disconnected),
            _ => None,
        }
    }
}

/// Registered AI agent session connected to a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub workspace_id: String,
    pub client_name: String,
    pub display_name: String,
    pub pid: Option<u32>,
    pub current_task: Option<String>,
    pub worktree_path: Option<String>,
    pub status: AgentStatus,
    pub last_heartbeat: i64,
    pub registered_at: i64,
}

/// Access mode for a file or glob lease.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    #[default]
    Exclusive,
    Shared,
}

impl LeaseMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Shared => "shared",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "exclusive" => Some(Self::Exclusive),
            "shared" => Some(Self::Shared),
            _ => None,
        }
    }
}

/// Time-bounded lease on a workspace-relative path or glob pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLease {
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub path_pattern: String,
    pub mode: LeaseMode,
    pub intent: String,
    pub acquired_at: i64,
    pub expires_at: i64,
}

/// Details of a conflict blocking a `claim_files` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseConflict {
    pub requested_path: String,
    pub held_by: String,
    pub held_pattern: String,
    pub mode: LeaseMode,
    pub intent: String,
    pub expires_in_secs: i64,
}

/// Event kinds recorded in the shared workspace activity log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    Claim,
    Release,
    EditSummary,
    Conflict,
    JobStart,
    JobEnd,
    Handoff,
    Note,
}

impl EventType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Release => "release",
            Self::EditSummary => "edit_summary",
            Self::Conflict => "conflict",
            Self::JobStart => "job_start",
            Self::JobEnd => "job_end",
            Self::Handoff => "handoff",
            Self::Note => "note",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "claim" => Some(Self::Claim),
            "release" => Some(Self::Release),
            "edit_summary" => Some(Self::EditSummary),
            "conflict" => Some(Self::Conflict),
            "job_start" => Some(Self::JobStart),
            "job_end" => Some(Self::JobEnd),
            "handoff" => Some(Self::Handoff),
            "note" => Some(Self::Note),
            _ => None,
        }
    }
}

/// Shared coordination event across all agents in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub id: i64,
    pub workspace_id: String,
    pub agent_id: Option<String>,
    pub client_name: String,
    pub event_type: EventType,
    pub paths: Vec<String>,
    pub summary: String,
    pub created_at: i64,
}

/// Category of a heavy build/test/service job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobCategory {
    #[default]
    Build,
    Test,
    DevServer,
    Docker,
    Custom,
}

impl JobCategory {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::DevServer => "dev_server",
            Self::Docker => "docker",
            Self::Custom => "custom",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "build" => Some(Self::Build),
            "test" => Some(Self::Test),
            "dev_server" => Some(Self::DevServer),
            "docker" => Some(Self::Docker),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Execution state of a tracked heavy job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Heavy build, test, or managed background service tracked by the Resource Guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavyJob {
    pub id: String,
    pub workspace_id: String,
    pub agent_id: Option<String>,
    pub command: String,
    pub category: JobCategory,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub status: JobStatus,
    pub cpu_weight: u32,
    pub ports: Vec<u16>,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub exit_code: Option<i32>,
}

/// Status of a cross-agent handoff snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    Open,
    PickedUp,
    Archived,
}

impl HandoffStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::PickedUp => "picked_up",
            Self::Archived => "archived",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "picked_up" => Some(Self::PickedUp),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

/// Standardized task snapshot for seamless switching between coding agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub id: String,
    pub workspace_id: String,
    pub from_agent_id: Option<String>,
    pub from_client: String,
    pub to_client_hint: Option<String>,
    pub title: String,
    pub goal: String,
    pub git_branch: Option<String>,
    pub git_commit: Option<String>,
    pub touched_files: Vec<String>,
    pub completed: Vec<String>,
    pub remaining: Vec<String>,
    pub blockers: Vec<String>,
    pub resume_prompt: String,
    pub status: HandoffStatus,
    pub picked_up_by: Option<String>,
    pub created_at: i64,
    pub picked_up_at: Option<i64>,
}

/// Untracked heavy OS process detected inside a managed workspace directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UntrackedHeavyProcess {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub workspace_root: String,
    pub cpu_percent: f32,
    pub memory_mb: u64,
}

/// Point-in-time system resource telemetry exposed in `workspace_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceSnapshot {
    pub cpu_percent: f32,
    pub ram_used_mb: u64,
    pub ram_free_mb: u64,
    #[serde(default)]
    pub swap_used_mb: u64,
    #[serde(default)]
    pub swap_total_mb: u64,
    #[serde(default)]
    pub load_avg_1m: f64,
    pub heavy_slots_used: u32,
    pub heavy_slots_max: u32,
    pub can_run_heavy_job: bool,
    #[serde(default)]
    pub untracked_heavy_processes: Vec<UntrackedHeavyProcess>,
}

impl Default for ResourceSnapshot {
    fn default() -> Self {
        Self {
            cpu_percent: 0.0,
            ram_used_mb: 0,
            ram_free_mb: 0,
            swap_used_mb: 0,
            swap_total_mb: 0,
            load_avg_1m: 0.0,
            heavy_slots_used: 0,
            heavy_slots_max: 1,
            can_run_heavy_job: true,
            untracked_heavy_processes: Vec::new(),
        }
    }
}
