//! Core domain models, configuration, runtime path resolution,
//! path/glob lease conflict detection, and IPC protocol definitions for Sema.

pub mod config;
pub mod conflict;
pub mod error;
pub mod handoff;
pub mod ipc;
pub mod model;
pub mod paths;

pub use config::{LeaseConfig, ResourceConfig, SemaConfig};
pub use conflict::{
    LeaseSpec, leases_conflict, normalize_pattern, normalize_workspace_relative, patterns_overlap,
};
pub use error::{Result, SemaError};
pub use ipc::{IpcPayload, IpcRequest, IpcResponse};
pub use model::{
    ActivityEvent, Agent, AgentStatus, EventType, FileLease, Handoff, HandoffStatus, HeavyJob,
    JobCategory, JobStatus, LeaseConflict, LeaseMode, ResourceSnapshot, UntrackedHeavyProcess,
    Workspace,
};
pub use paths::RuntimePaths;
