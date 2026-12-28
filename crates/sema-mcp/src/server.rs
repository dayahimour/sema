//! Stateless MCP stdio bridge translating JSON-RPC 2.0 tool/resource calls into `sema-daemon` IPC.

use sema_core::ipc::{
    AcquireJobSlotParams, ClaimFilesParams, CreateHandoffParams, IpcPayload, IpcRequest,
    LogNoteParams, PickupHandoffParams, RegisterAgentParams, RegisterServiceParams,
    ReleaseFilesParams, ReleaseJobSlotParams, ShowHandoffParams, StopServiceParams,
    WorkspaceStatusParams,
};
use sema_core::{JobCategory, LeaseMode, Result, SemaError};
use sema_daemon::DaemonClient;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::{debug, warn};

use crate::protocol::{
    DEFAULT_PROTOCOL_VERSION, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_INVALID_REQUEST,
    ERR_METHOD_NOT_FOUND, ERR_PARSE, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse,
    resources_list_value, tool_result_error, tool_result_ok, tools_list_value,
};

#[derive(Debug, Default)]
struct SessionState {
    agent_id: Option<String>,
    workspace_path: Option<String>,
    client_name: Option<String>,
    worktree_path: Option<String>,
}

/// MCP stdio server bridging a single AI agent window/session to the shared `sema-daemon`.
#[derive(Debug)]
pub struct McpServer {
    daemon: DaemonClient,
    default_workspace: String,
    default_client_name: String,
    session: SessionState,
}

impl McpServer {
    /// Creates a new MCP bridge connected to `daemon`.
    #[must_use]
    pub fn new(
        daemon: DaemonClient,
        default_workspace: String,
        default_client_name: String,
    ) -> Self {
        Self {
            daemon,
            default_workspace,
            default_client_name,
            session: SessionState::default(),
        }
    }

    /// Serves MCP JSON-RPC 2.0 over process `stdin`/`stdout`.
    ///
    /// **CRITICAL:** `stdout` is strictly reserved for newline-delimited JSON-RPC frames.
    pub async fn run_stdio(&mut self) -> Result<()> {
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        self.run_io(stdin, stdout).await
    }

    /// Serves MCP JSON-RPC 2.0 over arbitrary async reader/writer streams (enables deterministic tests).
    pub async fn run_io<R, W>(&mut self, mut reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();

        loop {
            line.clear();
            let bytes = reader.read_line(&mut line).await?;
            if bytes == 0 {
                break;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
                Ok(req) => self.handle_request(req).await,
                Err(err) => Some(JsonRpcResponse::err(
                    Value::Null,
                    ERR_PARSE,
                    format!("invalid JSON-RPC payload: {err}"),
                )),
            };

            if let Some(resp) = response {
                let mut encoded = serde_json::to_vec(&resp)?;
                encoded.push(b'\n');
                writer.write_all(&encoded).await?;
                writer.flush().await?;
            }
        }

        // Clean disconnect: immediately free active leases held by this MCP session on EOF.
        if let Some(agent_id) = self.session.agent_id.take() {
            debug!(agent_id = %agent_id, "MCP stdio closed; disconnecting agent session");
            let _ = self
                .daemon
                .send(&IpcRequest::DisconnectAgent { agent_id })
                .await;
        }

        Ok(())
    }

    async fn handle_request(&mut self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        if req.jsonrpc != JSONRPC_VERSION {
            let id = req.id.unwrap_or(Value::Null);
            return Some(JsonRpcResponse::err(
                id,
                ERR_INVALID_REQUEST,
                "jsonrpc field must be \"2.0\"",
            ));
        }

        // JSON-RPC notifications have no `id` and MUST NOT produce a response.
        let Some(id) = req.id else {
            debug!(method = %req.method, "received MCP notification");
            return None;
        };

        let resp = match req.method.as_str() {
            "initialize" => self.handle_initialize(id, req.params),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => JsonRpcResponse::ok(id, tools_list_value()),
            "tools/call" => self.handle_tools_call(id, req.params).await,
            "resources/list" => JsonRpcResponse::ok(id, resources_list_value()),
            "resources/read" => self.handle_resources_read(id, req.params).await,
            other => JsonRpcResponse::err(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("unsupported MCP method: {other}"),
            ),
        };

        Some(resp)
    }

    fn handle_initialize(&mut self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let mut negotiated_version = DEFAULT_PROTOCOL_VERSION.to_string();

        if let Some(p) = params {
            if let Some(client_ver) = p.get("protocolVersion").and_then(Value::as_str)
                && matches!(client_ver, "2024-11-05" | "2025-03-26" | "2025-06-18")
            {
                negotiated_version = client_ver.to_string();
            }
            if let Some(client_name) = p
                .get("clientInfo")
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
                && !client_name.trim().is_empty()
                && self.default_client_name == "custom"
            {
                self.default_client_name = client_name.trim().to_string();
            }
        }

        JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": negotiated_version,
                "capabilities": {
                    "tools": {},
                    "resources": {}
                },
                "serverInfo": {
                    "name": "sema",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
    }

    async fn handle_tools_call(&mut self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        #[derive(Deserialize)]
        struct ToolCallParams {
            name: String,
            #[serde(default)]
            arguments: Value,
        }

        let Some(raw) = params else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing params for tools/call");
        };

        let call: ToolCallParams = match serde_json::from_value(raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                return JsonRpcResponse::err(
                    id,
                    ERR_INVALID_PARAMS,
                    format!("invalid tools/call params: {err}"),
                );
            }
        };

        let args = if call.arguments.is_null() {
            json!({})
        } else {
            call.arguments
        };

        let result = match call.name.as_str() {
            "register_agent" => self.tool_register_agent(args).await,
            "workspace_status" => self.tool_workspace_status(args).await,
            "claim_files" => self.tool_claim_files(args).await,
            "release_files" => self.tool_release_files(args).await,
            "log_note" => self.tool_log_note(args).await,
            "acquire_job_slot" => self.tool_acquire_job_slot(args).await,
            "release_job_slot" => self.tool_release_job_slot(args).await,
            "register_service" => self.tool_register_service(args).await,
            "stop_service" => self.tool_stop_service(args).await,
            "create_handoff" => self.tool_create_handoff(args).await,
            "pickup_handoff" => self.tool_pickup_handoff(args).await,
            unknown => {
                return JsonRpcResponse::err(
                    id,
                    ERR_METHOD_NOT_FOUND,
                    format!("unknown Sema MCP tool: {unknown}"),
                );
            }
        };

        match result {
            Ok(val) => JsonRpcResponse::ok(id, tool_result_ok(&val)),
            Err(err) => {
                warn!(tool = %call.name, error = %err, "MCP tool call failed");
                JsonRpcResponse::ok(id, tool_result_error(&err.to_string()))
            }
        }
    }

    async fn handle_resources_read(&mut self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        #[derive(Deserialize)]
        struct ResourceReadParams {
            uri: String,
        }

        let Some(raw) = params else {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                "missing params for resources/read",
            );
        };
        let req: ResourceReadParams = match serde_json::from_value(raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                return JsonRpcResponse::err(
                    id,
                    ERR_INVALID_PARAMS,
                    format!("invalid resources/read params: {err}"),
                );
            }
        };

        let ws = self.active_workspace_path(None);
        match req.uri.as_str() {
            "sema://workspace/status" => {
                match self
                    .daemon
                    .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
                        workspace_path: ws,
                        include_recent_activity: 15,
                        agent_id: self.session.agent_id.clone(),
                    }))
                    .await
                {
                    Ok(IpcPayload::WorkspaceStatus(status)) => {
                        let text = serde_json::to_string_pretty(&status).unwrap_or_default();
                        JsonRpcResponse::ok(
                            id,
                            json!({
                                "contents": [{
                                    "uri": "sema://workspace/status",
                                    "mimeType": "application/json",
                                    "text": text
                                }]
                            }),
                        )
                    }
                    Ok(other) => JsonRpcResponse::err(
                        id,
                        ERR_INTERNAL,
                        format!("unexpected daemon response: {other:?}"),
                    ),
                    Err(err) => JsonRpcResponse::err(id, ERR_INTERNAL, err.to_string()),
                }
            }
            "sema://workspace/activity" => {
                match self
                    .daemon
                    .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
                        workspace_path: ws,
                        include_recent_activity: 50,
                        agent_id: self.session.agent_id.clone(),
                    }))
                    .await
                {
                    Ok(IpcPayload::WorkspaceStatus(status)) => {
                        let text = serde_json::to_string_pretty(&status.recent_activity)
                            .unwrap_or_default();
                        JsonRpcResponse::ok(
                            id,
                            json!({
                                "contents": [{
                                    "uri": "sema://workspace/activity",
                                    "mimeType": "application/json",
                                    "text": text
                                }]
                            }),
                        )
                    }
                    Ok(other) => JsonRpcResponse::err(
                        id,
                        ERR_INTERNAL,
                        format!("unexpected daemon response: {other:?}"),
                    ),
                    Err(err) => JsonRpcResponse::err(id, ERR_INTERNAL, err.to_string()),
                }
            }
            "sema://workspace/handoff/latest" => {
                match self
                    .daemon
                    .send_or_autostart(&IpcRequest::ShowHandoff(ShowHandoffParams {
                        workspace_path: ws,
                        handoff_id: None,
                    }))
                    .await
                {
                    Ok(IpcPayload::ShowHandoff(res)) => JsonRpcResponse::ok(
                        id,
                        json!({
                            "contents": [{
                                "uri": "sema://workspace/handoff/latest",
                                "mimeType": "text/markdown",
                                "text": res.markdown
                            }]
                        }),
                    ),
                    Ok(other) => JsonRpcResponse::err(
                        id,
                        ERR_INTERNAL,
                        format!("unexpected daemon response: {other:?}"),
                    ),
                    Err(err) => JsonRpcResponse::err(id, ERR_INTERNAL, err.to_string()),
                }
            }
            "sema://system/resources" => {
                match self
                    .daemon
                    .send_or_autostart(&IpcRequest::SystemResources)
                    .await
                {
                    Ok(IpcPayload::SystemResources(res)) => {
                        let text = serde_json::to_string_pretty(&res).unwrap_or_default();
                        JsonRpcResponse::ok(
                            id,
                            json!({
                                "contents": [{
                                    "uri": "sema://system/resources",
                                    "mimeType": "application/json",
                                    "text": text
                                }]
                            }),
                        )
                    }
                    Ok(other) => JsonRpcResponse::err(
                        id,
                        ERR_INTERNAL,
                        format!("unexpected daemon response: {other:?}"),
                    ),
                    Err(err) => JsonRpcResponse::err(id, ERR_INTERNAL, err.to_string()),
                }
            }
            other => JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                format!("unknown resource URI: {other}"),
            ),
        }
    }

    async fn tool_register_agent(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            workspace_path: Option<String>,
            client_name: Option<String>,
            task: Option<String>,
            worktree_path: Option<String>,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let client = parsed
            .client_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_client_name.clone());

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::RegisterAgent(RegisterAgentParams {
                workspace_path: ws.clone(),
                client_name: client.clone(),
                task: parsed.task,
                worktree_path: parsed.worktree_path.clone(),
                pid: Some(std::process::id()),
                agent_id: self.session.agent_id.clone(),
            }))
            .await?;

        match payload {
            IpcPayload::RegisterAgent(res) => {
                self.session.agent_id = Some(res.agent_id.clone());
                self.session.workspace_path = Some(ws);
                self.session.client_name = Some(client);
                self.session.worktree_path = parsed.worktree_path;
                Ok(serde_json::to_value(res)?)
            }
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_workspace_status(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            workspace_path: Option<String>,
            #[serde(default = "default_recent")]
            include_recent_activity: usize,
        }
        const fn default_recent() -> usize {
            15
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
                workspace_path: ws,
                include_recent_activity: parsed.include_recent_activity,
                agent_id: self.session.agent_id.clone(),
            }))
            .await?;

        match payload {
            IpcPayload::WorkspaceStatus(status) => Ok(serde_json::to_value(status)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_claim_files(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            paths: Vec<String>,
            #[serde(default)]
            mode: LeaseMode,
            intent: String,
            ttl_secs: Option<u64>,
            workspace_path: Option<String>,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::ClaimFiles(ClaimFilesParams {
                agent_id,
                workspace_path: ws,
                paths: parsed.paths,
                mode: parsed.mode,
                intent: parsed.intent,
                ttl_secs: parsed.ttl_secs,
            }))
            .await?;

        match payload {
            IpcPayload::ClaimFiles(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_release_files(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            #[serde(default)]
            paths: Vec<String>,
            #[serde(default)]
            release_all: bool,
            summary: Option<String>,
            workspace_path: Option<String>,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::ReleaseFiles(ReleaseFilesParams {
                agent_id,
                workspace_path: ws,
                paths: parsed.paths,
                release_all: parsed.release_all,
                summary: parsed.summary,
            }))
            .await?;

        match payload {
            IpcPayload::ReleaseFiles(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_log_note(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            summary: String,
            #[serde(default)]
            paths: Vec<String>,
            workspace_path: Option<String>,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::LogNote(LogNoteParams {
                agent_id,
                workspace_path: ws,
                summary: parsed.summary,
                paths: parsed.paths,
            }))
            .await?;

        match payload {
            IpcPayload::LogNote(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_acquire_job_slot(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            command: String,
            #[serde(default)]
            category: JobCategory,
            #[serde(default = "default_true")]
            wait: bool,
            #[serde(default = "default_timeout")]
            wait_timeout_secs: u64,
            workspace_path: Option<String>,
        }
        const fn default_true() -> bool {
            true
        }
        const fn default_timeout() -> u64 {
            120
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::AcquireJobSlot(AcquireJobSlotParams {
                agent_id: Some(agent_id),
                workspace_path: ws,
                command: parsed.command,
                category: parsed.category,
                wait: parsed.wait,
                wait_timeout_secs: parsed.wait_timeout_secs,
                pid: Some(std::process::id()),
                pgid: None,
            }))
            .await?;

        match payload {
            IpcPayload::AcquireJobSlot(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_release_job_slot(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            job_id: String,
            exit_code: Option<i32>,
            #[serde(default)]
            cancelled: bool,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::ReleaseJobSlot(ReleaseJobSlotParams {
                job_id: parsed.job_id,
                exit_code: parsed.exit_code,
                cancelled: parsed.cancelled,
            }))
            .await?;

        match payload {
            IpcPayload::ReleaseJobSlot(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_register_service(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            command: String,
            #[serde(default)]
            ports: Vec<u16>,
            pid: Option<u32>,
            note: Option<String>,
            workspace_path: Option<String>,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::RegisterService(RegisterServiceParams {
                agent_id: Some(agent_id),
                workspace_path: ws,
                command: parsed.command,
                ports: parsed.ports,
                pid: parsed.pid,
                note: parsed.note,
            }))
            .await?;

        match payload {
            IpcPayload::RegisterService(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_stop_service(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            service_id: String,
        }

        let parsed: Args = serde_json::from_value(args)?;
        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::StopService(StopServiceParams {
                service_id: parsed.service_id,
            }))
            .await?;

        match payload {
            IpcPayload::StopService(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_create_handoff(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            title: String,
            goal: String,
            #[serde(default)]
            completed: Vec<String>,
            #[serde(default)]
            remaining: Vec<String>,
            #[serde(default)]
            blockers: Vec<String>,
            resume_prompt: String,
            to_client_hint: Option<String>,
            #[serde(default)]
            touched_files: Vec<String>,
            #[serde(default = "default_true")]
            release_my_leases: bool,
            workspace_path: Option<String>,
        }
        const fn default_true() -> bool {
            true
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;
        let from_client = self
            .session
            .client_name
            .clone()
            .unwrap_or_else(|| self.default_client_name.clone());

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::CreateHandoff(CreateHandoffParams {
                agent_id: Some(agent_id),
                workspace_path: ws,
                from_client,
                title: parsed.title,
                goal: parsed.goal,
                completed: parsed.completed,
                remaining: parsed.remaining,
                blockers: parsed.blockers,
                resume_prompt: parsed.resume_prompt,
                to_client_hint: parsed.to_client_hint,
                touched_files: parsed.touched_files,
                release_my_leases: parsed.release_my_leases,
            }))
            .await?;

        match payload {
            IpcPayload::CreateHandoff(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    async fn tool_pickup_handoff(&mut self, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            handoff_id: Option<String>,
            #[serde(default = "default_true")]
            auto_claim_files: bool,
            workspace_path: Option<String>,
        }
        const fn default_true() -> bool {
            true
        }

        let parsed: Args = serde_json::from_value(args)?;
        let ws = self.active_workspace_path(parsed.workspace_path);
        let agent_id = self.ensure_registered(&ws).await?;

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::PickupHandoff(PickupHandoffParams {
                agent_id: Some(agent_id),
                workspace_path: ws,
                handoff_id: parsed.handoff_id,
                auto_claim_files: parsed.auto_claim_files,
            }))
            .await?;

        match payload {
            IpcPayload::PickupHandoff(res) => Ok(serde_json::to_value(res)?),
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload: {other:?}"
            ))),
        }
    }

    fn active_workspace_path(&self, override_path: Option<String>) -> String {
        override_path
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.session.workspace_path.clone())
            .unwrap_or_else(|| self.default_workspace.clone())
    }

    async fn ensure_registered(&mut self, workspace_path: &str) -> Result<String> {
        if let Some(id) = self.session.agent_id.clone() {
            return Ok(id);
        }

        let client_name = self
            .session
            .client_name
            .clone()
            .unwrap_or_else(|| self.default_client_name.clone());

        let payload = self
            .daemon
            .send_or_autostart(&IpcRequest::RegisterAgent(RegisterAgentParams {
                workspace_path: workspace_path.to_string(),
                client_name: client_name.clone(),
                task: None,
                worktree_path: self.session.worktree_path.clone(),
                pid: Some(std::process::id()),
                agent_id: None,
            }))
            .await?;

        match payload {
            IpcPayload::RegisterAgent(res) => {
                self.session.agent_id = Some(res.agent_id.clone());
                self.session.workspace_path = Some(workspace_path.to_string());
                self.session.client_name = Some(client_name);
                Ok(res.agent_id)
            }
            other => Err(SemaError::Protocol(format!(
                "unexpected daemon payload during lazy registration: {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use sema_core::{RuntimePaths, SemaConfig};
    use sema_daemon::DaemonServer;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    use super::*;

    async fn rpc_call(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        msg: Value,
    ) -> Result<Value> {
        let mut encoded = serde_json::to_vec(&msg)?;
        encoded.push(b'\n');
        writer.write_all(&encoded).await?;
        writer.flush().await?;

        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let parsed: Value = serde_json::from_str(line.trim())?;
        Ok(parsed)
    }

    fn extract_tool_json(resp: &Value) -> Result<Value> {
        let text = resp
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(|c| c.get(0))
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .ok_or_else(|| SemaError::Protocol(format!("missing tool text content in {resp}")))?;
        Ok(serde_json::from_str(text)?)
    }

    #[tokio::test]
    async fn two_concurrent_mcp_clients_coordinate_and_recover_on_disconnect() -> Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let ws_dir = tempfile::tempdir()?;
        let ws_path = std::fs::canonicalize(ws_dir.path())?
            .to_string_lossy()
            .to_string();

        let paths = RuntimePaths::from_dir(runtime_dir.path());
        let daemon_handle = DaemonServer::new(paths.clone(), SemaConfig::default())
            .spawn_background()
            .await?;

        // Spawn MCP session 1 (antigravity) over in-memory duplex stdio.
        let (mut c1_in, s1_in) = duplex(8192);
        let (s1_out, c1_out) = duplex(8192);
        let mut c1_reader = BufReader::new(c1_out);
        let mut srv1 = McpServer::new(
            DaemonClient::new(paths.clone()),
            ws_path.clone(),
            "custom".to_string(),
        );
        let srv1_task =
            tokio::spawn(async move { srv1.run_io(BufReader::new(s1_in), s1_out).await });

        // Spawn MCP session 2 (claude-code) over in-memory duplex stdio.
        let (mut c2_in, s2_in) = duplex(8192);
        let (s2_out, c2_out) = duplex(8192);
        let mut c2_reader = BufReader::new(c2_out);
        let mut srv2 = McpServer::new(
            DaemonClient::new(paths.clone()),
            ws_path.clone(),
            "custom".to_string(),
        );
        let srv2_task =
            tokio::spawn(async move { srv2.run_io(BufReader::new(s2_in), s2_out).await });

        // 1. Initialize both MCP sessions.
        let init1 = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "clientInfo": { "name": "antigravity", "version": "1.0" }
                }
            }),
        )
        .await?;
        assert_eq!(init1["result"]["serverInfo"]["name"], "sema");

        // Send initialized notification (expects NO response).
        c1_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await?;
        c1_in.flush().await?;

        let init2 = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "clientInfo": { "name": "claude-code", "version": "1.0" }
                }
            }),
        )
        .await?;
        assert_eq!(init2["result"]["serverInfo"]["name"], "sema");

        // 2. Verify tools/list exposes all 11 Phase 1 + Phase 2 + Phase 3 tools.
        let tools_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await?;
        let tools = tools_resp["result"]["tools"]
            .as_array()
            .ok_or_else(|| SemaError::Protocol("tools/list missing array".to_string()))?;
        assert_eq!(tools.len(), 11);

        // 3. Client 1 lazily registers & claims `src/auth/**`.
        let claim1_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "claim_files",
                    "arguments": {
                        "paths": ["src/auth/**"],
                        "intent": "Implementing JWT refresh"
                    }
                }
            }),
        )
        .await?;
        let claim1 = extract_tool_json(&claim1_resp)?;
        assert_eq!(claim1["granted"], true);

        // 4. Client 2 tries overlapping `src/auth/jwt.rs` -> gets structured conflict!
        let claim2_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "claim_files",
                    "arguments": {
                        "paths": ["src/auth/jwt.rs"],
                        "intent": "Touching JWT too"
                    }
                }
            }),
        )
        .await?;
        let claim2 = extract_tool_json(&claim2_resp)?;
        assert_eq!(claim2["granted"], false);
        assert_eq!(claim2["conflicts"][0]["held_by"], "antigravity#1");

        // 5. Read MCP resource `sema://workspace/status` and `sema://workspace/activity`.
        let res_status = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "resources/read",
                "params": { "uri": "sema://workspace/status" }
            }),
        )
        .await?;
        assert_eq!(
            res_status["result"]["contents"][0]["uri"],
            "sema://workspace/status"
        );

        let res_activity = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "resources/read",
                "params": { "uri": "sema://workspace/activity" }
            }),
        )
        .await?;
        assert_eq!(
            res_activity["result"]["contents"][0]["uri"],
            "sema://workspace/activity"
        );

        // 6. Simulate Client 1 closing / crashing (EOF on stdin) -> leases freed automatically!
        drop(c1_in);
        drop(c1_reader);
        srv1_task
            .await
            .map_err(|e| SemaError::Ipc(e.to_string()))??;

        // 7. Client 2 retries claiming `src/auth/jwt.rs` -> now granted!
        let claim2_retry_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "claim_files",
                    "arguments": {
                        "paths": ["src/auth/jwt.rs"],
                        "intent": "Taking over JWT after peer disconnect"
                    }
                }
            }),
        )
        .await?;
        let claim2_retry = extract_tool_json(&claim2_retry_resp)?;
        assert_eq!(claim2_retry["granted"], true);

        drop(c2_in);
        drop(c2_reader);
        srv2_task
            .await
            .map_err(|e| SemaError::Ipc(e.to_string()))??;
        daemon_handle.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn mcp_resource_guard_services_and_external_edit_warning_work_end_to_end() -> Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let ws_dir = tempfile::tempdir()?;
        let ws_root = std::fs::canonicalize(ws_dir.path())?;
        std::fs::create_dir_all(ws_root.join("src"))?;
        let ws_path = ws_root.to_string_lossy().to_string();

        // Use relaxed RAM/CPU thresholds so CI/busy laptops test slot serialization deterministically.
        let mut cfg = SemaConfig::default();
        cfg.resources.max_heavy_slots = 1;
        cfg.resources.max_cpu_percent = 100.0;
        cfg.resources.min_free_ram_mb = 1;

        let paths = RuntimePaths::from_dir(runtime_dir.path());
        let daemon_handle = DaemonServer::new(paths.clone(), cfg)
            .spawn_background()
            .await?;

        let (mut c1_in, s1_in) = duplex(8192);
        let (s1_out, c1_out) = duplex(8192);
        let mut c1_reader = BufReader::new(c1_out);
        let mut srv1 = McpServer::new(
            DaemonClient::new(paths.clone()),
            ws_path.clone(),
            "antigravity".to_string(),
        );
        let srv1_task =
            tokio::spawn(async move { srv1.run_io(BufReader::new(s1_in), s1_out).await });

        let (mut c2_in, s2_in) = duplex(8192);
        let (s2_out, c2_out) = duplex(8192);
        let mut c2_reader = BufReader::new(c2_out);
        let mut srv2 = McpServer::new(
            DaemonClient::new(paths.clone()),
            ws_path.clone(),
            "claude-code".to_string(),
        );
        let srv2_task =
            tokio::spawn(async move { srv2.run_io(BufReader::new(s2_in), s2_out).await });

        // 1. Client 1 acquires heavy job slot.
        let j1_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "acquire_job_slot",
                    "arguments": {
                        "command": "cargo test --workspace",
                        "category": "test",
                        "wait": false
                    }
                }
            }),
        )
        .await?;
        let j1 = extract_tool_json(&j1_resp)?;
        assert_eq!(j1["granted"], true);
        let job_id = j1["job_id"]
            .as_str()
            .ok_or_else(|| SemaError::Protocol("missing job_id".to_string()))?
            .to_string();

        // 2. Client 2 tries acquiring with wait=false -> denied with heavy_slot_busy and blocking_jobs!
        let j2_denied_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "acquire_job_slot",
                    "arguments": {
                        "command": "cargo build --release",
                        "category": "build",
                        "wait": false
                    }
                }
            }),
        )
        .await?;
        let j2_denied = extract_tool_json(&j2_denied_resp)?;
        assert_eq!(j2_denied["granted"], false);
        assert_eq!(j2_denied["reason"], "heavy_slot_busy");
        assert_eq!(
            j2_denied["blocking_jobs"][0]["command"],
            "cargo test --workspace"
        );

        // 3. Client 1 releases slot -> Client 2 succeeds!
        let rel_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "release_job_slot",
                    "arguments": { "job_id": job_id, "exit_code": 0 }
                }
            }),
        )
        .await?;
        let rel = extract_tool_json(&rel_resp)?;
        assert_eq!(rel["released"], true);

        let j2_ok_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "acquire_job_slot",
                    "arguments": {
                        "command": "cargo build --release",
                        "category": "build",
                        "wait": false
                    }
                }
            }),
        )
        .await?;
        let j2_ok = extract_tool_json(&j2_ok_resp)?;
        assert_eq!(j2_ok["granted"], true);
        let job2_id = j2_ok["job_id"]
            .as_str()
            .ok_or_else(|| SemaError::Protocol("missing job2_id".to_string()))?
            .to_string();
        let _ = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "release_job_slot",
                    "arguments": { "job_id": job2_id, "exit_code": 0 }
                }
            }),
        )
        .await?;

        // 4. Port conflict detection via register_service / stop_service.
        let svc1_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "register_service",
                    "arguments": {
                        "command": "npm run dev",
                        "ports": [3000],
                        "note": "Vite frontend"
                    }
                }
            }),
        )
        .await?;
        let svc1 = extract_tool_json(&svc1_resp)?;
        assert_eq!(svc1["port_conflicts"].as_array().map(Vec::len), Some(0));
        let svc1_id = svc1["service_id"]
            .as_str()
            .ok_or_else(|| SemaError::Protocol("missing service_id".to_string()))?
            .to_string();

        let svc2_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "register_service",
                    "arguments": {
                        "command": "vite --port 3000",
                        "ports": [3000]
                    }
                }
            }),
        )
        .await?;
        let svc2 = extract_tool_json(&svc2_resp)?;
        assert_eq!(svc2["port_conflicts"][0]["port"], 3000);
        assert_eq!(svc2["port_conflicts"][0]["owner"], "antigravity#1");

        let stop_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "stop_service",
                    "arguments": { "service_id": svc1_id }
                }
            }),
        )
        .await?;
        let stop = extract_tool_json(&stop_resp)?;
        assert_eq!(stop["stopped"], true);

        // 5. Read `sema://system/resources` MCP resource.
        let sys_res = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "resources/read",
                "params": { "uri": "sema://system/resources" }
            }),
        )
        .await?;
        assert_eq!(
            sys_res["result"]["contents"][0]["uri"],
            "sema://system/resources"
        );

        // 6. Claim a file and modify it externally -> watcher delivers warning banner!
        let _ = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "claim_files",
                    "arguments": {
                        "paths": ["src/auth.rs"],
                        "intent": "Editing auth"
                    }
                }
            }),
        )
        .await?;

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        std::fs::write(ws_root.join("src/auth.rs"), "// rogue external edit\n")?;

        let mut saw_warning = false;
        for attempt in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let status_resp = rpc_call(
                &mut c1_in,
                &mut c1_reader,
                json!({
                    "jsonrpc": "2.0",
                    "id": 100 + attempt,
                    "method": "tools/call",
                    "params": {
                        "name": "workspace_status",
                        "arguments": {}
                    }
                }),
            )
            .await?;
            let status_json = extract_tool_json(&status_resp)?;
            if let Some(warnings) = status_json["warnings"].as_array()
                && warnings
                    .iter()
                    .any(|w| w.as_str().is_some_and(|s| s.contains("src/auth.rs")))
            {
                saw_warning = true;
                break;
            }
        }
        assert!(
            saw_warning,
            "expected external edit warning banner for leased src/auth.rs"
        );

        // 7. End-to-end handoff round-trip: Client 1 creates handoff -> releases lease -> Client 2 picks up & inherits lease!
        let ho_create_resp = rpc_call(
            &mut c1_in,
            &mut c1_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 200,
                "method": "tools/call",
                "params": {
                    "name": "create_handoff",
                    "arguments": {
                        "title": "Finish auth refactor",
                        "goal": "Complete JWT rotation",
                        "completed": ["Updated key loader"],
                        "remaining": ["Add refresh endpoint tests"],
                        "resume_prompt": "Continue editing src/auth.rs and run cargo test",
                        "to_client_hint": "claude-code",
                        "release_my_leases": true
                    }
                }
            }),
        )
        .await?;
        let ho_created = extract_tool_json(&ho_create_resp)?;
        assert!(ho_created["handoff_id"].as_str().is_some());
        assert!(ws_root.join(".sema/handoffs/latest.md").exists());

        // Read `sema://workspace/handoff/latest` MCP resource.
        let ho_res = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 201,
                "method": "resources/read",
                "params": { "uri": "sema://workspace/handoff/latest" }
            }),
        )
        .await?;
        assert!(
            ho_res["result"]["contents"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Finish auth refactor"))
        );

        // Client 2 picks up the handoff and automatically inherits the `src/auth.rs` lease!
        let ho_pickup_resp = rpc_call(
            &mut c2_in,
            &mut c2_reader,
            json!({
                "jsonrpc": "2.0",
                "id": 202,
                "method": "tools/call",
                "params": {
                    "name": "pickup_handoff",
                    "arguments": { "auto_claim_files": true }
                }
            }),
        )
        .await?;
        let ho_picked = extract_tool_json(&ho_pickup_resp)?;
        assert_eq!(ho_picked["handoff"]["title"], "Finish auth refactor");
        assert_eq!(ho_picked["handoff"]["status"], "picked_up");
        assert!(
            ho_picked["claimed_files"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == "src/auth.rs"))
        );

        // 8. Verify pre-edit hook blocks another agent from editing Client 2's inherited lease!
        let hook_client = DaemonClient::new(paths.clone());
        let hook_res = hook_client
            .send(&IpcRequest::CheckEditHook(
                sema_core::ipc::CheckEditHookParams {
                    workspace_path: ws_path.clone(),
                    file_path: "src/auth.rs".to_string(),
                    agent_id: None,
                    client_name: Some("cursor#1".to_string()),
                    worktree_path: None,
                    auto_claim: false,
                },
            ))
            .await?;
        match hook_res {
            IpcPayload::HookDecision(dec) => {
                assert!(!dec.allowed);
                assert!(
                    dec.message
                        .as_deref()
                        .is_some_and(|m| m.contains("[sema] BLOCKED"))
                );
            }
            other => {
                return Err(SemaError::Protocol(format!(
                    "unexpected hook response: {other:?}"
                )));
            }
        }

        drop(c1_in);
        drop(c1_reader);
        drop(c2_in);
        drop(c2_reader);
        srv1_task
            .await
            .map_err(|e| SemaError::Ipc(e.to_string()))??;
        srv2_task
            .await
            .map_err(|e| SemaError::Ipc(e.to_string()))??;
        daemon_handle.shutdown().await?;
        Ok(())
    }
}
