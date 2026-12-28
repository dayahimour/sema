//! Async Unix Domain Socket IPC server and background lease reaper.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sema_core::ipc::{IpcPayload, IpcRequest, IpcResponse};
use sema_core::{Result, RuntimePaths, SemaConfig, SemaError};
use sema_store::{SemaStore, now_unix_secs};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::process::is_pid_alive;

/// Maximum single IPC frame size (2 MiB) to guard against unbounded memory use.
const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Running background daemon server handle (primarily for embedded control and tests).
#[derive(Debug)]
pub struct DaemonHandle {
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<Result<()>>,
}

impl DaemonHandle {
    /// Signals graceful shutdown and awaits daemon termination.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.shutdown_tx.send(true);
        self.join
            .await
            .map_err(|err| SemaError::Ipc(format!("daemon task join error: {err}")))?
    }
}

/// Persistent local Sema coordinator daemon.
#[derive(Debug)]
pub struct DaemonServer {
    paths: RuntimePaths,
    config: SemaConfig,
}

impl DaemonServer {
    /// Creates a new daemon instance bound to `paths` with `config`.
    #[must_use]
    pub fn new(paths: RuntimePaths, config: SemaConfig) -> Self {
        Self { paths, config }
    }

    /// Runs the daemon in the foreground until `SIGINT`, `SIGTERM`, or `IpcRequest::Shutdown`.
    pub async fn run_foreground(self) -> Result<()> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });
        self.run_until(shutdown_tx, shutdown_rx).await
    }

    /// Spawns the daemon onto the current Tokio runtime and returns a handle once bound and ready.
    pub async fn spawn_background(self) -> Result<DaemonHandle> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
        let server_tx = shutdown_tx.clone();

        let join = tokio::spawn(async move {
            self.run_with_ready_signal(server_tx, shutdown_rx, Some(ready_tx))
                .await
        });

        ready_rx
            .await
            .map_err(|_| SemaError::Ipc("daemon exited before becoming ready".to_string()))??;

        Ok(DaemonHandle { shutdown_tx, join })
    }

    async fn run_until(
        self,
        shutdown_tx: watch::Sender<bool>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        self.run_with_ready_signal(shutdown_tx, shutdown_rx, None)
            .await
    }

    async fn run_with_ready_signal(
        self,
        shutdown_tx: watch::Sender<bool>,
        mut shutdown_rx: watch::Receiver<bool>,
        ready_tx: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    ) -> Result<()> {
        let setup_res = self.prepare_socket_and_store();
        let (listener, store, _lock_guard) = match setup_res {
            Ok(parts) => {
                if let Some(tx) = ready_tx {
                    let _ = tx.send(Ok(()));
                }
                parts
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(tx) = ready_tx {
                    let _ = tx.send(Err(SemaError::Ipc(msg)));
                }
                return Err(err);
            }
        };

        let started_at = Instant::now();
        let store = Arc::new(Mutex::new(store));

        // Spawn background lease & dead-agent reaper.
        let reaper_store = Arc::clone(&store);
        let reaper_interval = Duration::from_secs(self.config.leases.reaper_interval_secs);
        let agent_stale_secs = self.config.leases.agent_stale_secs;
        let mut reaper_shutdown = shutdown_rx.clone();
        let reaper_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(reaper_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let store_clone = Arc::clone(&reaper_store);
                        let res = tokio::task::spawn_blocking(move || {
                            let Ok(mut guard) = store_clone.lock() else {
                                return Err(SemaError::Storage("store mutex poisoned".to_string()));
                            };
                            guard.reap_expired(now_unix_secs(), agent_stale_secs, is_pid_alive)
                        })
                        .await;

                        match res {
                            Ok(Ok(report)) => {
                                if report.expired_leases > 0 || report.disconnected_agents > 0 {
                                    info!(
                                        expired_leases = report.expired_leases,
                                        disconnected_agents = report.disconnected_agents,
                                        released_dead_leases = report.released_dead_agent_leases,
                                        "reaper cleaned up stale state"
                                    );
                                }
                            }
                            Ok(Err(err)) => warn!(error = %err, "reaper pass failed"),
                            Err(err) => warn!(error = %err, "reaper task join failed"),
                        }
                    }
                    _ = reaper_shutdown.changed() => {
                        if *reaper_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        info!(
            socket = %self.paths.socket_path.display(),
            db = %self.paths.db_path.display(),
            pid = std::process::id(),
            "sema-daemon listening"
        );

        let default_ttl = self.config.leases.default_ttl_secs;

        loop {
            tokio::select! {
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let conn_store = Arc::clone(&store);
                            let conn_shutdown = shutdown_tx.clone();
                            tokio::spawn(async move {
                                if let Err(err) = handle_connection(
                                    stream,
                                    conn_store,
                                    started_at,
                                    default_ttl,
                                    conn_shutdown,
                                ).await {
                                    debug!(error = %err, "ipc client connection ended with error");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to accept Unix socket connection");
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        info!("sema-daemon shutting down gracefully");
                        break;
                    }
                }
            }
        }

        reaper_handle.abort();
        cleanup_runtime_files(&self.paths);
        Ok(())
    }

    fn prepare_socket_and_store(&self) -> Result<(UnixListener, SemaStore, LockFileGuard)> {
        self.paths.ensure_dirs()?;

        // Acquire exclusive advisory lock on daemon.lock to eliminate concurrent auto-spawn races.
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.paths.lock_path)?;

        lock_file.try_lock().map_err(|err| {
            SemaError::Ipc(format!(
                "another sema-daemon instance already holds {}: {err}",
                self.paths.lock_path.display()
            ))
        })?;

        // Remove stale socket file if present (we already hold the exclusive lock).
        if self.paths.socket_path.exists() {
            std::fs::remove_file(&self.paths.socket_path)?;
        }

        let listener = UnixListener::bind(&self.paths.socket_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &self.paths.socket_path,
                std::fs::Permissions::from_mode(0o600),
            )?;
        }

        let mut pid_file = File::create(&self.paths.pid_path)?;
        writeln!(pid_file, "{}", std::process::id())?;

        let store = SemaStore::open(&self.paths.db_path)?;
        Ok((listener, store, LockFileGuard { _file: lock_file }))
    }
}

struct LockFileGuard {
    _file: File,
}

fn cleanup_runtime_files(paths: &RuntimePaths) {
    let _ = std::fs::remove_file(&paths.socket_path);
    let _ = std::fs::remove_file(&paths.pid_path);
}

async fn handle_connection(
    stream: UnixStream,
    store: Arc<Mutex<SemaStore>>,
    started_at: Instant,
    default_ttl: u64,
    shutdown_tx: watch::Sender<bool>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut buf = Vec::with_capacity(1024);

    loop {
        buf.clear();
        let bytes = read_bounded_line(&mut reader, &mut buf, MAX_FRAME_BYTES).await?;
        if bytes == 0 {
            return Ok(());
        }

        let line = std::str::from_utf8(&buf)
            .map_err(|err| SemaError::Protocol(format!("non-utf8 ipc frame: {err}")))?
            .trim();
        if line.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<IpcRequest>(line) {
            Ok(req) => dispatch_request(req, &store, started_at, default_ttl, &shutdown_tx).await,
            Err(err) => IpcResponse::Err {
                code: "PROTOCOL_ERROR".to_string(),
                message: format!("invalid IPC request JSON: {err}"),
            },
        };

        let mut encoded = serde_json::to_vec(&response)?;
        encoded.push(b'\n');
        write_half.write_all(&encoded).await?;
        write_half.flush().await?;
    }
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(SemaError::Protocol(format!(
                    "IPC frame exceeded maximum size of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(SemaError::Protocol(format!(
                "IPC frame exceeded maximum size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

async fn dispatch_request(
    req: IpcRequest,
    store: &Arc<Mutex<SemaStore>>,
    started_at: Instant,
    default_ttl: u64,
    shutdown_tx: &watch::Sender<bool>,
) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Ok {
            payload: IpcPayload::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                uptime_secs: started_at.elapsed().as_secs(),
            },
        },
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(true);
            IpcResponse::Ok {
                payload: IpcPayload::Ack,
            }
        }
        other => {
            let store_clone = Arc::clone(store);
            let res = tokio::task::spawn_blocking(move || {
                execute_store_request(other, &store_clone, default_ttl)
            })
            .await;
            match res {
                Ok(Ok(payload)) => IpcResponse::Ok { payload },
                Ok(Err(err)) => IpcResponse::Err {
                    code: err.code().to_string(),
                    message: err.to_string(),
                },
                Err(err) => IpcResponse::Err {
                    code: "INTERNAL_ERROR".to_string(),
                    message: format!("store task panicked or cancelled: {err}"),
                },
            }
        }
    }
}

fn execute_store_request(
    req: IpcRequest,
    store: &Arc<Mutex<SemaStore>>,
    default_ttl: u64,
) -> Result<IpcPayload> {
    let mut guard = store
        .lock()
        .map_err(|_| SemaError::Storage("store mutex poisoned".to_string()))?;

    match req {
        IpcRequest::RegisterAgent(params) => {
            Ok(IpcPayload::RegisterAgent(guard.register_agent(&params)?))
        }
        IpcRequest::WorkspaceStatus(params) => Ok(IpcPayload::WorkspaceStatus(
            guard.workspace_status(&params)?,
        )),
        IpcRequest::ClaimFiles(params) => Ok(IpcPayload::ClaimFiles(guard.claim_files(&params)?)),
        IpcRequest::ReleaseFiles(params) => {
            Ok(IpcPayload::ReleaseFiles(guard.release_files(&params)?))
        }
        IpcRequest::LogNote(params) => Ok(IpcPayload::LogNote(guard.log_note(&params)?)),
        IpcRequest::ListLeases(params) => Ok(IpcPayload::LeaseList(guard.list_leases(&params)?)),
        IpcRequest::UnlockLease(params) => {
            Ok(IpcPayload::UnlockLease(guard.unlock_lease(&params)?))
        }
        IpcRequest::Heartbeat { agent_id } => {
            guard.heartbeat(&agent_id, default_ttl)?;
            Ok(IpcPayload::Ack)
        }
        IpcRequest::DisconnectAgent { agent_id } => {
            guard.disconnect_agent(&agent_id)?;
            Ok(IpcPayload::Ack)
        }
        IpcRequest::Ping | IpcRequest::Shutdown => Ok(IpcPayload::Ack),
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        match &mut sigterm {
            Some(term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
