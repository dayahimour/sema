//! JSON-RPC 2.0 and Model Context Protocol (MCP) message types and tool schemas.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const JSONRPC_VERSION: &str = "2.0";
pub const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

// Standard JSON-RPC 2.0 error codes.
pub const ERR_PARSE: i32 = -32700;
pub const ERR_INVALID_REQUEST: i32 = -32600;
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
pub const ERR_INVALID_PARAMS: i32 = -32602;
pub const ERR_INTERNAL: i32 = -32603;

/// Incoming JSON-RPC 2.0 request or notification.
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

/// Outgoing JSON-RPC 2.0 response.
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    #[must_use]
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    #[must_use]
    pub fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Returns the MCP `tools/list` response payload for Phase 1 tools.
#[must_use]
pub fn tools_list_value() -> Value {
    json!({
        "tools": [
            {
                "name": "register_agent",
                "description": "Registers or updates the current AI agent session identity and task in the local Sema coordinator.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace_path": {
                            "type": "string",
                            "description": "Absolute path to the workspace or repository root."
                        },
                        "client_name": {
                            "type": "string",
                            "description": "Client identifier such as antigravity, claude-code, cursor, codex, opencode, windsurf, or custom."
                        },
                        "task": {
                            "type": ["string", "null"],
                            "description": "Short description of the current task."
                        },
                        "worktree_path": {
                            "type": ["string", "null"],
                            "description": "Optional git worktree path if operating in an isolated worktree."
                        }
                    },
                    "required": ["workspace_path", "client_name"]
                }
            },
            {
                "name": "workspace_status",
                "description": "Returns active peer agents, active file leases, system resource availability, running jobs, open handoffs, and recent coordination activity.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace_path": {
                            "type": "string",
                            "description": "Absolute path to the workspace root (defaults to current session workspace)."
                        },
                        "include_recent_activity": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 200,
                            "default": 15,
                            "description": "Maximum number of recent coordination events to include."
                        }
                    }
                }
            },
            {
                "name": "claim_files",
                "description": "Atomically acquires exclusive (write) or shared (read) time-bounded leases on workspace-relative paths or glob patterns before editing.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "paths": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "Workspace-relative file paths, directories, or glob patterns (e.g. 'src/auth.rs', 'src/auth/**')."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["exclusive", "shared"],
                            "default": "exclusive",
                            "description": "Lease mode: 'exclusive' for editing, 'shared' for read/watch."
                        },
                        "intent": {
                            "type": "string",
                            "description": "Short explanation of why the agent is claiming these files."
                        },
                        "ttl_secs": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 3600,
                            "default": 300,
                            "description": "Lease TTL in seconds (auto-reaped if agent crashes)."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    },
                    "required": ["paths", "intent"]
                }
            },
            {
                "name": "release_files",
                "description": "Releases held file leases after completing edits and records a brief summary to the shared workspace activity feed.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "paths": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Paths or patterns to release."
                        },
                        "release_all": {
                            "type": "boolean",
                            "default": false,
                            "description": "If true, releases all leases currently held by this agent."
                        },
                        "summary": {
                            "type": ["string", "null"],
                            "description": "Concise 1-2 sentence summary of what changed so peer agents stay informed."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    }
                }
            },
            {
                "name": "log_note",
                "description": "Posts a short coordination note to the shared activity feed without modifying file leases.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "summary": {
                            "type": "string",
                            "description": "Short coordination message for peer agents."
                        },
                        "paths": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Optional list of affected workspace-relative paths."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    },
                    "required": ["summary"]
                }
            },
            {
                "name": "acquire_job_slot",
                "description": "Acquires a guarded heavy-job execution slot before running CPU/RAM-intensive commands (cargo build/test, npm build, pytest, docker build). Queues fairly in FIFO order or returns a structured BUSY/pressure response.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The heavy command about to be executed."
                        },
                        "category": {
                            "type": "string",
                            "enum": ["build", "test", "docker", "custom"],
                            "default": "build",
                            "description": "Category of the heavy job."
                        },
                        "wait": {
                            "type": "boolean",
                            "default": true,
                            "description": "If true, wait in the FIFO queue until a slot opens (up to wait_timeout_secs). If false, return immediately if busy."
                        },
                        "wait_timeout_secs": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 3600,
                            "default": 120,
                            "description": "Maximum seconds to wait in queue when wait=true."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    },
                    "required": ["command"]
                }
            },
            {
                "name": "release_job_slot",
                "description": "Releases a previously acquired heavy-job execution slot once the build/test completes or fails.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "job_id": {
                            "type": "string",
                            "description": "Job ID returned by acquire_job_slot."
                        },
                        "exit_code": {
                            "type": ["integer", "null"],
                            "description": "Exit status code of the finished command."
                        },
                        "cancelled": {
                            "type": "boolean",
                            "default": false,
                            "description": "Set true if the command was aborted/cancelled."
                        }
                    },
                    "required": ["job_id"]
                }
            },
            {
                "name": "register_service",
                "description": "Registers a long-running background service (e.g. dev server, watcher) and its bound localhost ports so peer agents reuse it instead of colliding on EADDRINUSE.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "Command running the service (e.g. 'npm run dev')."
                        },
                        "ports": {
                            "type": "array",
                            "items": { "type": "integer", "minimum": 1, "maximum": 65535 },
                            "default": [],
                            "description": "Localhost ports served by this service."
                        },
                        "pid": {
                            "type": ["integer", "null"],
                            "description": "Optional OS PID of the service process for liveness tracking."
                        },
                        "note": {
                            "type": ["string", "null"],
                            "description": "Short human-readable description of the service."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    },
                    "required": ["command"]
                }
            },
            {
                "name": "stop_service",
                "description": "Marks a previously registered background service as stopped and frees its recorded ports.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "service_id": {
                            "type": "string",
                            "description": "Service ID returned by register_service."
                        }
                    },
                    "required": ["service_id"]
                }
            },
            {
                "name": "create_handoff",
                "description": "Captures a Git-enriched structured handoff snapshot and writes .sema/handoffs/latest.md so another coding agent can seamlessly continue the task.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Short title for the handoff." },
                        "goal": { "type": "string", "description": "Overall task objective." },
                        "completed": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Completed milestones or edits."
                        },
                        "remaining": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Remaining steps for the next agent."
                        },
                        "blockers": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Important errors, constraints, or decisions."
                        },
                        "resume_prompt": {
                            "type": "string",
                            "description": "Ready-to-execute instruction for the next agent."
                        },
                        "to_client_hint": {
                            "type": ["string", "null"],
                            "description": "Optional preferred target agent (e.g. antigravity, claude-code, cursor)."
                        },
                        "touched_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "default": [],
                            "description": "Additional workspace-relative paths touched."
                        },
                        "release_my_leases": {
                            "type": "boolean",
                            "default": true,
                            "description": "Release this agent's active file leases upon creating the handoff."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    },
                    "required": ["title", "goal", "resume_prompt"]
                }
            },
            {
                "name": "pickup_handoff",
                "description": "Retrieves the latest open handoff (or a specific handoff_id), marks it picked up by this agent, and optionally claims its touched files automatically.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "handoff_id": {
                            "type": ["string", "null"],
                            "description": "Optional handoff ID; defaults to latest open handoff."
                        },
                        "auto_claim_files": {
                            "type": "boolean",
                            "default": true,
                            "description": "Automatically acquire exclusive leases on non-conflicting touched files."
                        },
                        "workspace_path": {
                            "type": "string",
                            "description": "Optional workspace path override."
                        }
                    }
                }
            }
        ]
    })
}

/// Returns the MCP `resources/list` response payload for Phase 1 resources.
#[must_use]
pub fn resources_list_value() -> Value {
    json!({
        "resources": [
            {
                "uri": "sema://workspace/status",
                "name": "Workspace Status",
                "description": "Live JSON snapshot of active agents, file leases, and system resources.",
                "mimeType": "application/json"
            },
            {
                "uri": "sema://workspace/activity",
                "name": "Workspace Activity Feed",
                "description": "Last 50 coordination events across all agents in this workspace.",
                "mimeType": "application/json"
            },
            {
                "uri": "sema://workspace/handoff/latest",
                "name": "Latest Handoff",
                "description": "Latest open handoff snapshot rendered as ready-to-paste Markdown.",
                "mimeType": "text/markdown"
            },
            {
                "uri": "sema://system/resources",
                "name": "System Resources",
                "description": "Real-time CPU, RAM, swap, load average, active heavy slots, and untracked heavy processes.",
                "mimeType": "application/json"
            }
        ]
    })
}

/// Formats a successful MCP tool call response with JSON text content.
#[must_use]
pub fn tool_result_ok(payload: &Value) -> Value {
    let text = serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [
            {
                "type": "text",
                "text": text
            }
        ],
        "isError": false
    })
}

/// Formats an MCP tool call error response without crashing the JSON-RPC transport.
#[must_use]
pub fn tool_result_error(message: &str) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message
            }
        ],
        "isError": true
    })
}
