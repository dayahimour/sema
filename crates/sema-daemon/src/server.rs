//! Async Unix Domain Socket IPC server, telemetry loop, filesystem watcher, and lease reaper.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sema_core::ipc::{
    AcquireJobSlotParams, AcquireJobSlotResult, CheckExecHookParams, HookDecision, IpcPayload,
    IpcRequest, IpcResponse, ReleaseJobSlotResult,
};
use sema_core::paths::canonicalize_workspace_root;
use sema_core::{Result, RuntimePaths, SemaConfig, SemaError};
use sema_guard::monitor::is_heavy_command;
use sema_guard::{AcquireOutcome, HeavyJobQueue, ResourceMonitor};
use sema_store::{SemaStore, now_unix_secs};
use sema_watcher::{FsChangeEvent, WorkspaceWatcher};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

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

#[derive(Clone)]
struct DaemonState {
    store: Arc<Mutex<SemaStore>>,
    job_queue: HeavyJobQueue,
    watcher: Arc<Mutex<WorkspaceWatcher>>,
    pending_warnings: Arc<Mutex<HashMap<String, Vec<String>>>>,
    started_at: Instant,
    default_ttl_secs: u64,
}

impl DaemonState {
    fn ensure_watching(&self, workspace_path: &str) {
        if let Ok(root) = canonicalize_workspace_root(Path::new(workspace_path))
            && let Ok(mut watcher) = self.watcher.lock()
            && let Err(err) = watcher.watch_workspace(&root)
        {
            debug!(workspace = %root.display(), error = %err, "could not watch workspace");
        }
    }

    fn drain_warnings_for(&self, agent_id: Option<&str>) -> Vec<String> {
        let Ok(mut map) = self.pending_warnings.lock() else {
            return Vec::new();
        };
        match agent_id {
            Some(aid) => map.remove(aid).unwrap_or_default(),
            None => map.values().flat_map(|v| v.iter().cloned()).collect(),
        }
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

        let (fs_tx, fs_rx) = mpsc::channel::<FsChangeEvent>(256);
        let mut watcher = WorkspaceWatcher::new(Duration::from_millis(200), fs_tx);
        let store = Arc::new(Mutex::new(store));

        // Watch any pre-existing workspaces recorded in SQLite.
        if let Ok(mut guard) = store.lock()
            && let Ok(roots) = guard.list_workspace_roots()
        {
            for root in roots {
                let _ = watcher.watch_workspace(Path::new(&root));
            }
        }

        let job_queue = HeavyJobQueue::new(self.config.resources.clone());
        let state = DaemonState {
            store: Arc::clone(&store),
            job_queue: job_queue.clone(),
            watcher: Arc::new(Mutex::new(watcher)),
            pending_warnings: Arc::new(Mutex::new(HashMap::new())),
            started_at: Instant::now(),
            default_ttl_secs: self.config.leases.default_ttl_secs,
        };

        // Take one immediate initial telemetry sample so `workspace_status` has real RAM/CPU right away.
        {
            let init_queue = job_queue.clone();
            let init_cfg = self.config.resources.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut monitor = ResourceMonitor::new();
                let sample = monitor.sample(&init_cfg, &[], &HashSet::new());
                init_queue.update_telemetry(sample);
            })
            .await;
        }

        // Spawn background OS telemetry sampler (every 2s).
        let telemetry_handle = spawn_telemetry_loop(
            Arc::clone(&store),
            job_queue.clone(),
            self.config.resources.clone(),
            shutdown_rx.clone(),
        );

        // Spawn background lease + dead-agent + dead-job reaper.
        let reaper_handle = spawn_reaper_loop(
            Arc::clone(&store),
            job_queue,
            Duration::from_secs(self.config.leases.reaper_interval_secs),
            self.config.leases.agent_stale_secs,
            shutdown_rx.clone(),
        );

        // Spawn filesystem watcher conflict consumer.
        let watcher_handle = spawn_fs_watcher_consumer(
            fs_rx,
            Arc::clone(&store),
            Arc::clone(&state.pending_warnings),
            shutdown_rx.clone(),
        );

        info!(
            socket = %self.paths.socket_path.display(),
            db = %self.paths.db_path.display(),
            pid = std::process::id(),
            "sema-daemon listening"
        );

        loop {
            tokio::select! {
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let conn_state = state.clone();
                            let conn_shutdown = shutdown_tx.clone();
                            tokio::spawn(async move {
                                if let Err(err) = handle_connection(
                                    stream,
                                    conn_state,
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

        telemetry_handle.abort();
        reaper_handle.abort();
        watcher_handle.abort();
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

fn spawn_telemetry_loop(
    store: Arc<Mutex<SemaStore>>,
    job_queue: HeavyJobQueue,
    resource_config: sema_core::ResourceConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let monitor = Arc::new(Mutex::new(ResourceMonitor::new()));
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let store_c = Arc::clone(&store);
                    let monitor_c = Arc::clone(&monitor);
                    let cfg_c = resource_config.clone();
                    let queue_c = job_queue.clone();

                    let _ = tokio::task::spawn_blocking(move || {
                        let (workspaces, tracked_pids) = match store_c.lock() {
                            Ok(mut guard) => {
                                let ws = guard.list_workspace_roots().unwrap_or_default();
                                let pids: HashSet<u32> = guard
                                    .list_tracked_job_pids()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .collect();
                                (ws, pids)
                            }
                            Err(_) => return,
                        };
                        if let Ok(mut mon) = monitor_c.lock() {
                            let sample = mon.sample(&cfg_c, &workspaces, &tracked_pids);
                            queue_c.update_telemetry(sample);
                        }
                    })
                    .await;
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

fn spawn_reaper_loop(
    store: Arc<Mutex<SemaStore>>,
    job_queue: HeavyJobQueue,
    interval: Duration,
    agent_stale_secs: u64,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let store_clone = Arc::clone(&store);
                    let queue_clone = job_queue.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let Ok(mut guard) = store_clone.lock() else {
                            return Err(SemaError::Storage("store mutex poisoned".to_string()));
                        };
                        let now = now_unix_secs();
                        let lease_report = guard.reap_expired(now, agent_stale_secs, is_pid_alive)?;
                        let dead_jobs = guard.reap_dead_jobs(now, is_pid_alive)?;
                        Ok((lease_report, dead_jobs))
                    })
                    .await;

                    match res {
                        Ok(Ok((report, dead_jobs))) => {
                            if !dead_jobs.is_empty() {
                                queue_clone.release_many(&dead_jobs);
                                info!(reaped_jobs = dead_jobs.len(), "reaper freed dead heavy job slots");
                            }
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
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

fn spawn_fs_watcher_consumer(
    mut fs_rx: mpsc::Receiver<FsChangeEvent>,
    store: Arc<Mutex<SemaStore>>,
    pending_warnings: Arc<Mutex<HashMap<String, Vec<String>>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut recent_dedup: HashMap<(String, String), Instant> = HashMap::new();
        loop {
            tokio::select! {
                maybe_ev = fs_rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };

                    // Rate-limit identical (workspace, path) notifications within 3s.
                    let key = (ev.workspace_root.clone(), ev.rel_path.clone());
                    let now_inst = Instant::now();
                    if recent_dedup.get(&key).is_some_and(|prev| now_inst.duration_since(*prev) < Duration::from_secs(3)) {
                        continue;
                    }
                    recent_dedup.insert(key, now_inst);
                    if recent_dedup.len() > 1024 {
                        recent_dedup.retain(|_, t| now_inst.duration_since(*t) < Duration::from_secs(10));
                    }

                    let store_c = Arc::clone(&store);
                    let ws_root = ev.workspace_root;
                    let rel_path = ev.rel_path;
                    let res = tokio::task::spawn_blocking(move || {
                        let Ok(mut guard) = store_c.lock() else {
                            return Ok(Vec::new());
                        };
                        guard.record_external_conflict_if_leased(&ws_root, &rel_path, now_unix_secs())
                    })
                    .await;

                    if let Ok(Ok(warnings)) = res
                        && !warnings.is_empty()
                        && let Ok(mut map) = pending_warnings.lock()
                    {
                        for (agent_id, banner) in warnings {
                            warn!(agent_id = %agent_id, warning = %banner, "external edit conflict detected");
                            let list = map.entry(agent_id).or_default();
                            if !list.contains(&banner) {
                                list.push(banner);
                            }
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

async fn handle_connection(
    stream: UnixStream,
    state: DaemonState,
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
            Ok(req) => dispatch_request(req, &state, &shutdown_tx).await,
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
    state: &DaemonState,
    shutdown_tx: &watch::Sender<bool>,
) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            uptime_secs: state.started_at.elapsed().as_secs(),
        }),
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(true);
            IpcResponse::ok(IpcPayload::Ack)
        }
        IpcRequest::SystemResources => {
            IpcResponse::ok(IpcPayload::SystemResources(state.job_queue.snapshot()))
        }
        IpcRequest::CheckExecHook(params) => handle_check_exec_hook(params, state).await,
        IpcRequest::AcquireJobSlot(params) => handle_acquire_job_slot(params, state).await,
        IpcRequest::ReleaseJobSlot(params) => {
            state.job_queue.release(&params.job_id);
            let store_clone = Arc::clone(&state.store);
            let res = tokio::task::spawn_blocking(move || {
                let mut guard = store_clone
                    .lock()
                    .map_err(|_| SemaError::Storage("store mutex poisoned".to_string()))?;
                let released = guard.finish_heavy_job(
                    &params.job_id,
                    params.exit_code,
                    params.cancelled,
                    now_unix_secs(),
                )?;
                Ok::<_, SemaError>(IpcPayload::ReleaseJobSlot(ReleaseJobSlotResult {
                    released,
                    exit_code: params.exit_code,
                }))
            })
            .await;
            flatten_blocking_result(res)
        }
        other => {
            // Ensure filesystem watcher covers referenced workspace.
            match &other {
                IpcRequest::RegisterAgent(p) => state.ensure_watching(&p.workspace_path),
                IpcRequest::WorkspaceStatus(p) => state.ensure_watching(&p.workspace_path),
                IpcRequest::ClaimFiles(p) => state.ensure_watching(&p.workspace_path),
                _ => {}
            }

            let state_clone = state.clone();
            let res =
                tokio::task::spawn_blocking(move || execute_store_request(other, &state_clone))
                    .await;
            flatten_blocking_result(res)
        }
    }
}

async fn handle_check_exec_hook(params: CheckExecHookParams, state: &DaemonState) -> IpcResponse {
    let ws_cfg = canonicalize_workspace_root(Path::new(&params.workspace_path))
        .ok()
        .and_then(|root| SemaConfig::load_for_workspace(&root).ok())
        .unwrap_or_default();

    if !is_heavy_command(&params.command, &ws_cfg.resources) {
        return IpcResponse::ok(IpcPayload::HookDecision(HookDecision {
            allowed: true,
            reason: None,
            message: None,
        }));
    }

    let snap = state.job_queue.snapshot();
    if snap.can_run_heavy_job {
        return IpcResponse::ok(IpcPayload::HookDecision(HookDecision {
            allowed: true,
            reason: None,
            message: None,
        }));
    }

    let store_clone = Arc::clone(&state.store);
    let blocking = tokio::task::spawn_blocking(move || {
        store_clone
            .lock()
            .ok()
            .and_then(|mut g| g.list_running_heavy_jobs(now_unix_secs()).ok())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let blocking_summary = blocking
        .first()
        .map(|b| format!("Active build by {} (`{}`). ", b.owner, b.command))
        .unwrap_or_default();

    let msg = format!(
        "[sema] DEFERRED: {blocking_summary}CPU: {:.1}%, RAM free: {} MiB, slots: {}/{}. Wait or run via `sema run -- {}` to queue safely.",
        snap.cpu_percent,
        snap.ram_free_mb,
        snap.heavy_slots_used,
        snap.heavy_slots_max,
        params.command
    );

    IpcResponse::ok(IpcPayload::HookDecision(HookDecision {
        allowed: false,
        reason: Some("resource_guard_busy".to_string()),
        message: Some(msg),
    }))
}

async fn handle_acquire_job_slot(params: AcquireJobSlotParams, state: &DaemonState) -> IpcResponse {
    state.ensure_watching(&params.workspace_path);
    let provisional_token = format!("pending_{}", Uuid::now_v7());
    let timeout = Duration::from_secs(params.wait_timeout_secs.clamp(1, 3600));

    match state
        .job_queue
        .acquire(provisional_token.clone(), params.wait, timeout)
        .await
    {
        AcquireOutcome::Granted { resources, .. } => {
            let store_clone = Arc::clone(&state.store);
            let queue_clone = state.job_queue.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut guard = store_clone
                    .lock()
                    .map_err(|_| SemaError::Storage("store mutex poisoned".to_string()))?;
                guard.record_heavy_job_running(&params, now_unix_secs())
            })
            .await;

            match res {
                Ok(Ok(job_id)) => {
                    queue_clone.rebind_token(&provisional_token, job_id.clone());
                    IpcResponse::ok(IpcPayload::AcquireJobSlot(AcquireJobSlotResult::Granted {
                        granted: true,
                        job_id,
                        cpu_percent: resources.cpu_percent,
                        ram_free_mb: resources.ram_free_mb,
                    }))
                }
                Ok(Err(err)) => {
                    queue_clone.release(&provisional_token);
                    IpcResponse::Err {
                        code: err.code().to_string(),
                        message: err.to_string(),
                    }
                }
                Err(err) => {
                    queue_clone.release(&provisional_token);
                    IpcResponse::Err {
                        code: "INTERNAL_ERROR".to_string(),
                        message: format!("store task failed: {err}"),
                    }
                }
            }
        }
        AcquireOutcome::Denied { reason, resources } => {
            let store_clone = Arc::clone(&state.store);
            let blocking_jobs = tokio::task::spawn_blocking(move || {
                store_clone
                    .lock()
                    .ok()
                    .and_then(|mut g| g.list_running_heavy_jobs(now_unix_secs()).ok())
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();

            IpcResponse::ok(IpcPayload::AcquireJobSlot(AcquireJobSlotResult::Denied {
                granted: false,
                reason: reason.as_str().to_string(),
                blocking_jobs,
                resources,
                advice: reason.advice().to_string(),
            }))
        }
    }
}

fn flatten_blocking_result(
    res: std::result::Result<Result<IpcPayload>, tokio::task::JoinError>,
) -> IpcResponse {
    match res {
        Ok(Ok(payload)) => IpcResponse::ok(payload),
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

fn execute_store_request(req: IpcRequest, state: &DaemonState) -> Result<IpcPayload> {
    let mut guard = state
        .store
        .lock()
        .map_err(|_| SemaError::Storage("store mutex poisoned".to_string()))?;

    match req {
        IpcRequest::RegisterAgent(params) => {
            Ok(IpcPayload::RegisterAgent(guard.register_agent(&params)?))
        }
        IpcRequest::WorkspaceStatus(params) => {
            let mut status = guard.workspace_status(&params)?;
            status.resources = state.job_queue.snapshot();
            status.warnings = state.drain_warnings_for(params.agent_id.as_deref());
            Ok(IpcPayload::WorkspaceStatus(status))
        }
        IpcRequest::ClaimFiles(params) => Ok(IpcPayload::ClaimFiles(guard.claim_files(&params)?)),
        IpcRequest::ReleaseFiles(params) => {
            Ok(IpcPayload::ReleaseFiles(guard.release_files(&params)?))
        }
        IpcRequest::LogNote(params) => Ok(IpcPayload::LogNote(guard.log_note(&params)?)),
        IpcRequest::ListLeases(params) => Ok(IpcPayload::LeaseList(guard.list_leases(&params)?)),
        IpcRequest::UnlockLease(params) => {
            Ok(IpcPayload::UnlockLease(guard.unlock_lease(&params)?))
        }
        IpcRequest::RegisterService(params) => Ok(IpcPayload::RegisterService(
            guard.register_service(&params, now_unix_secs())?,
        )),
        IpcRequest::StopService(params) => Ok(IpcPayload::StopService(
            guard.stop_service(&params, now_unix_secs())?,
        )),
        IpcRequest::CreateHandoff(params) => Ok(IpcPayload::CreateHandoff(
            guard.create_handoff(&params, now_unix_secs())?,
        )),
        IpcRequest::PickupHandoff(params) => Ok(IpcPayload::PickupHandoff(
            guard.pickup_handoff(&params, now_unix_secs())?,
        )),
        IpcRequest::ListHandoffs(params) => {
            Ok(IpcPayload::ListHandoffs(guard.list_handoffs(&params)?))
        }
        IpcRequest::ShowHandoff(params) => {
            Ok(IpcPayload::ShowHandoff(guard.show_handoff(&params)?))
        }
        IpcRequest::CheckEditHook(params) => Ok(IpcPayload::HookDecision(
            guard.check_edit_hook(&params, now_unix_secs())?,
        )),
        IpcRequest::PostEditHook(params) => {
            guard.record_post_edit_hook(&params, now_unix_secs())?;
            Ok(IpcPayload::Ack)
        }
        IpcRequest::Heartbeat { agent_id } => {
            guard.heartbeat(&agent_id, state.default_ttl_secs)?;
            Ok(IpcPayload::Ack)
        }
        IpcRequest::DisconnectAgent { agent_id } => {
            guard.disconnect_agent(&agent_id)?;
            Ok(IpcPayload::Ack)
        }
        IpcRequest::Ping
        | IpcRequest::Shutdown
        | IpcRequest::SystemResources
        | IpcRequest::CheckExecHook(_)
        | IpcRequest::AcquireJobSlot(_)
        | IpcRequest::ReleaseJobSlot(_) => Ok(IpcPayload::Ack),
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
