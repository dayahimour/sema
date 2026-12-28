//! Thin async Unix Domain Socket IPC client with automatic on-demand daemon spawning.

use std::process::Stdio;
use std::time::Duration;

use sema_core::ipc::{IpcPayload, IpcRequest, IpcResponse};
use sema_core::{Result, RuntimePaths, SemaError};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::debug;

/// Client connecting CLI commands, hooks, and `sema mcp` bridges to `sema-daemon`.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    paths: RuntimePaths,
}

impl DaemonClient {
    /// Creates a client targeting `paths`.
    #[must_use]
    pub fn new(paths: RuntimePaths) -> Self {
        Self { paths }
    }

    /// Resolves default runtime paths and constructs a client.
    pub fn from_env() -> Result<Self> {
        Ok(Self::new(RuntimePaths::resolve()?))
    }

    /// Returns the runtime paths targeted by this client.
    #[must_use]
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// Sends an IPC request to an already-running daemon without auto-starting it.
    pub async fn send(&self, req: &IpcRequest) -> Result<IpcPayload> {
        let stream = UnixStream::connect(&self.paths.socket_path)
            .await
            .map_err(|err| {
                SemaError::Ipc(format!(
                    "failed to connect to daemon socket {}: {err}",
                    self.paths.socket_path.display()
                ))
            })?;

        let (read_half, mut write_half) = stream.into_split();
        let mut payload = serde_json::to_vec(req)?;
        payload.push(b'\n');
        write_half.write_all(&payload).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(SemaError::Ipc(
                "daemon closed IPC connection before sending a response".to_string(),
            ));
        }

        let resp: IpcResponse = serde_json::from_str(line.trim())?;
        match resp {
            IpcResponse::Ok { payload } => Ok(*payload),
            IpcResponse::Err { code, message } => {
                Err(SemaError::Ipc(format!("[{code}] {message}")))
            }
        }
    }

    /// Checks whether a local daemon is currently responding on the socket.
    pub async fn ping(&self) -> Result<IpcPayload> {
        self.send(&IpcRequest::Ping).await
    }

    /// Sends a request, transparently auto-spawning `sema daemon --foreground` if not running yet.
    pub async fn send_or_autostart(&self, req: &IpcRequest) -> Result<IpcPayload> {
        match self.send(req).await {
            Ok(payload) => Ok(payload),
            Err(_) if !self.is_running().await => {
                self.spawn_daemon().await?;
                self.send(req).await
            }
            Err(err) => Err(err),
        }
    }

    /// Returns `true` if `Ping` succeeds on the configured Unix socket.
    pub async fn is_running(&self) -> bool {
        self.ping().await.is_ok()
    }

    /// Spawns a detached `sema daemon --foreground` background process and waits until it answers `Ping`.
    pub async fn spawn_daemon(&self) -> Result<()> {
        self.paths.ensure_dirs()?;
        let exe = resolve_spawnable_sema_exe();

        debug!(exe = %exe.display(), socket = %self.paths.socket_path.display(), "auto-spawning sema-daemon");

        let mut cmd = std::process::Command::new(&exe);
        cmd.args(["daemon", "--foreground"])
            .env("SEMA_STATE_DIR", &self.paths.state_dir)
            .env("SEMA_SOCKET_PATH", &self.paths.socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Detach into its own process group so exiting the spawning CLI/MCP host
            // never tears down the persistent local coordinator daemon.
            cmd.process_group(0);
        }

        let _child = cmd.spawn().map_err(|err| {
            SemaError::Ipc(format!(
                "failed to spawn sema daemon using '{}': {err}",
                exe.display()
            ))
        })?;

        // Poll with progressive backoff up to ~3 seconds.
        let mut delay_ms = 20u64;
        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if self.ping().await.is_ok() {
                return Ok(());
            }
            delay_ms = (delay_ms + 30).min(200);
        }

        Err(SemaError::Ipc(format!(
            "timed out waiting for auto-started sema-daemon at {}",
            self.paths.socket_path.display()
        )))
    }
}

/// Resolves a live, executable path to the `sema` binary even if the running process's
/// original binary was replaced on disk (on Linux, `/proc/self/exe` gains a ` (deleted)` suffix).
fn resolve_spawnable_sema_exe() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let exe_str = exe.to_string_lossy();
        if let Some(stripped) = exe_str.strip_suffix(" (deleted)") {
            let candidate = std::path::PathBuf::from(stripped);
            if candidate.exists() {
                return candidate;
            }
        }
        if exe.exists() {
            return exe;
        }
    }

    if let Some(arg0) = std::env::args_os().next() {
        let candidate = std::path::PathBuf::from(arg0);
        if candidate.exists() {
            return candidate;
        }
    }

    std::path::PathBuf::from("sema")
}

#[cfg(test)]
mod tests {
    use sema_core::ipc::{ClaimFilesParams, ClaimFilesResult, RegisterAgentParams};
    use sema_core::{LeaseMode, SemaConfig};

    use super::*;
    use crate::server::DaemonServer;

    #[tokio::test]
    async fn daemon_ipc_roundtrip_with_two_concurrent_clients() -> Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let ws_dir = tempfile::tempdir()?;
        let ws_path = std::fs::canonicalize(ws_dir.path())?
            .to_string_lossy()
            .to_string();

        let paths = RuntimePaths::from_dir(runtime_dir.path());
        let handle = DaemonServer::new(paths.clone(), SemaConfig::default())
            .spawn_background()
            .await?;

        let client = DaemonClient::new(paths);

        // Verify Ping.
        let pong = client.ping().await?;
        assert!(matches!(pong, IpcPayload::Pong { .. }));

        // Register two peers concurrently.
        let req1 = IpcRequest::RegisterAgent(RegisterAgentParams {
            workspace_path: ws_path.clone(),
            client_name: "antigravity".to_string(),
            task: Some("Core API".to_string()),
            worktree_path: None,
            pid: Some(std::process::id()),
            agent_id: None,
        });
        let req2 = IpcRequest::RegisterAgent(RegisterAgentParams {
            workspace_path: ws_path.clone(),
            client_name: "claude-code".to_string(),
            task: Some("Tests".to_string()),
            worktree_path: None,
            pid: Some(std::process::id()),
            agent_id: None,
        });
        let (r1, r2) = tokio::join!(client.send(&req1), client.send(&req2));

        let a1 = match r1? {
            IpcPayload::RegisterAgent(res) => res,
            other => {
                return Err(SemaError::Protocol(format!(
                    "unexpected payload: {other:?}"
                )));
            }
        };
        let a2 = match r2? {
            IpcPayload::RegisterAgent(res) => res,
            other => {
                return Err(SemaError::Protocol(format!(
                    "unexpected payload: {other:?}"
                )));
            }
        };

        // Agent 1 claims `src/auth/**`, Agent 2 tries overlapping `src/auth/login.rs`.
        let c1 = client
            .send(&IpcRequest::ClaimFiles(ClaimFilesParams {
                agent_id: a1.agent_id.clone(),
                workspace_path: ws_path.clone(),
                paths: vec!["src/auth/**".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Refactor auth".to_string(),
                ttl_secs: Some(60),
            }))
            .await?;
        assert!(matches!(
            c1,
            IpcPayload::ClaimFiles(ClaimFilesResult::Granted { granted: true, .. })
        ));

        let c2 = client
            .send(&IpcRequest::ClaimFiles(ClaimFilesParams {
                agent_id: a2.agent_id.clone(),
                workspace_path: ws_path.clone(),
                paths: vec!["src/auth/login.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Edit login".to_string(),
                ttl_secs: Some(60),
            }))
            .await?;
        assert!(matches!(
            c2,
            IpcPayload::ClaimFiles(ClaimFilesResult::Conflict { granted: false, .. })
        ));

        // Agent 2 claims non-overlapping `tests/auth_test.rs` -> succeeds!
        let c3 = client
            .send(&IpcRequest::ClaimFiles(ClaimFilesParams {
                agent_id: a2.agent_id,
                workspace_path: ws_path,
                paths: vec!["tests/auth_test.rs".to_string()],
                mode: LeaseMode::Exclusive,
                intent: "Add auth tests".to_string(),
                ttl_secs: Some(60),
            }))
            .await?;
        assert!(matches!(
            c3,
            IpcPayload::ClaimFiles(ClaimFilesResult::Granted { granted: true, .. })
        ));

        handle.shutdown().await?;
        Ok(())
    }
}
