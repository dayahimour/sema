//! Single Pure Rust binary (`sema`) entry point.

use std::fs::OpenOptions;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use sema_core::ipc::{
    IpcPayload, IpcRequest, ListLeasesParams, UnlockLeaseParams, WorkspaceStatusParams,
};
use sema_core::paths::canonicalize_workspace_root;
use sema_core::{RuntimePaths, SemaConfig};
use sema_daemon::{DaemonClient, DaemonServer};
use sema_mcp::McpServer;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "sema",
    version,
    about = "Local multi-agent coordinator, resource guard, and handoff engine (Pure Rust)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage or run the persistent local coordinator daemon.
    Daemon(DaemonArgs),

    /// Run the Model Context Protocol (MCP) stdio bridge server for an AI agent.
    Mcp(McpArgs),

    /// Show live workspace agents, active file leases, resources, and recent activity.
    Status(StatusArgs),

    /// Inspect or manually force-unlock active file leases.
    Lease(LeaseArgs),
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// Run the daemon in the foreground instead of detaching.
    #[arg(long)]
    foreground: bool,

    /// Gracefully stop the running daemon.
    #[arg(long, conflicts_with = "foreground")]
    stop: bool,

    /// Check whether the daemon is running and print runtime diagnostics.
    #[arg(long, conflicts_with_all = ["foreground", "stop"])]
    status: bool,
}

#[derive(Debug, Args)]
struct McpArgs {
    /// Default workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Default client name if the agent omits it (e.g. antigravity, claude-code, cursor).
    #[arg(long, default_value = "custom")]
    client: String,
}

#[derive(Debug, Args)]
struct StatusArgs {
    /// Workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Number of recent activity events to display.
    #[arg(long, default_value_t = 10)]
    activity: usize,

    /// Emit raw JSON output instead of human-readable tables.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct LeaseArgs {
    #[command(subcommand)]
    action: LeaseAction,
}

#[derive(Debug, Subcommand)]
enum LeaseAction {
    /// List active file leases.
    List {
        /// Workspace directory (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// List leases across all managed workspaces.
        #[arg(long)]
        all: bool,

        /// Emit raw JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Force-unlock one or more active leases (human override).
    Unlock {
        /// Specific lease ID (e.g. ls_0194...).
        lease_id: Option<String>,

        /// Unlock all leases matching this workspace-relative path or glob pattern.
        #[arg(long)]
        path: Option<String>,

        /// Unlock every active lease in the workspace (or globally with --global).
        #[arg(long)]
        all: bool,

        /// Workspace directory (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = RuntimePaths::resolve().context("failed to resolve Sema runtime paths")?;

    match cli.command {
        Commands::Daemon(args) => handle_daemon(args, paths).await,
        Commands::Mcp(args) => handle_mcp(args, paths).await,
        Commands::Status(args) => handle_status(args, paths).await,
        Commands::Lease(args) => handle_lease(args, paths).await,
    }
}

/// Initializes structured tracing strictly to the daemon log file (or stderr),
/// guaranteeing zero log pollution on stdout (essential for `sema mcp`).
fn init_logging(paths: &RuntimePaths, to_file_only: bool) {
    let filter = EnvFilter::try_from_env("SEMA_LOG").unwrap_or_else(|_| EnvFilter::new("info"));

    if to_file_only
        && paths.ensure_dirs().is_ok()
        && let Ok(file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log_path)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(file)
            .try_init();
        return;
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

async fn handle_daemon(args: DaemonArgs, paths: RuntimePaths) -> Result<()> {
    let client = DaemonClient::new(paths.clone());

    if args.status {
        match client.ping().await {
            Ok(IpcPayload::Pong {
                version,
                pid,
                uptime_secs,
            }) => {
                println!("sema-daemon is running");
                println!("  version: {version}");
                println!("  pid:     {pid}");
                println!("  uptime:  {uptime_secs}s");
                println!("  socket:  {}", paths.socket_path.display());
                println!("  db:      {}", paths.db_path.display());
                return Ok(());
            }
            Ok(_) => bail!("unexpected response from daemon"),
            Err(_) => {
                println!("sema-daemon is not running");
                println!("  expected socket: {}", paths.socket_path.display());
                return Ok(());
            }
        }
    }

    if args.stop {
        match client.send(&IpcRequest::Shutdown).await {
            Ok(_) => {
                println!("sema-daemon stopped");
                return Ok(());
            }
            Err(_) => {
                println!("sema-daemon is not running");
                return Ok(());
            }
        }
    }

    if args.foreground {
        init_logging(&paths, true);
        let config = SemaConfig::default();
        DaemonServer::new(paths, config)
            .run_foreground()
            .await
            .context("sema-daemon exited with error")?;
        return Ok(());
    }

    // Default: ensure background daemon is running.
    if let Ok(IpcPayload::Pong { pid, .. }) = client.ping().await {
        println!(
            "sema-daemon already running (pid={pid}, socket={})",
            paths.socket_path.display()
        );
        return Ok(());
    }

    client
        .spawn_daemon()
        .await
        .context("failed to start sema-daemon")?;
    if let Ok(IpcPayload::Pong { pid, .. }) = client.ping().await {
        println!(
            "sema-daemon started (pid={pid}, socket={})",
            paths.socket_path.display()
        );
    }
    Ok(())
}

async fn handle_mcp(args: McpArgs, paths: RuntimePaths) -> Result<()> {
    // CRITICAL MCP RULE: never write logs to stdout.
    init_logging(&paths, true);

    let ws_dir = match args.workspace {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    let canonical = canonicalize_workspace_root(&ws_dir)
        .context("failed to resolve workspace root for MCP session")?;
    let client = DaemonClient::new(paths);

    let mut server = McpServer::new(client, canonical.to_string_lossy().to_string(), args.client);
    server
        .run_stdio()
        .await
        .context("MCP stdio server terminated with error")
}

async fn handle_status(args: StatusArgs, paths: RuntimePaths) -> Result<()> {
    let ws_dir = match args.workspace {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    let canonical = canonicalize_workspace_root(&ws_dir)?;
    let client = DaemonClient::new(paths);

    let payload = client
        .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
            workspace_path: canonical.to_string_lossy().to_string(),
            include_recent_activity: args.activity,
            agent_id: None,
        }))
        .await
        .context("failed to fetch workspace status")?;

    let IpcPayload::WorkspaceStatus(status) = payload else {
        bail!("unexpected response payload from daemon");
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    println!(
        "Workspace: {} ({})",
        status.workspace_root, status.workspace_id
    );
    println!(
        "Resources: heavy slots {}/{} (can_run={})",
        status.resources.heavy_slots_used,
        status.resources.heavy_slots_max,
        status.resources.can_run_heavy_job
    );
    println!();

    println!("Active Agents ({}):", status.agents.len());
    if status.agents.is_empty() {
        println!("  (none)");
    } else {
        for agent in &status.agents {
            let task = agent.task.as_deref().unwrap_or("-");
            let leases = if agent.leased_paths.is_empty() {
                "none".to_string()
            } else {
                agent.leased_paths.join(", ")
            };
            println!(
                "  - {:<18} [{:?}] seen {}s ago | task: {} | leases: {}",
                agent.display_name, agent.status, agent.last_seen_secs_ago, task, leases
            );
        }
    }
    println!();

    println!("Active Leases ({}):", status.active_leases.len());
    if status.active_leases.is_empty() {
        println!("  (none)");
    } else {
        for lease in &status.active_leases {
            println!(
                "  - {} | {:<28} | {:<9} | owner: {:<16} | ttl: {}s | {}",
                lease.id,
                lease.path_pattern,
                lease.mode.as_str(),
                lease.owner,
                lease.expires_in_secs,
                lease.intent
            );
        }
    }

    if !status.recent_activity.is_empty() {
        println!();
        println!("Recent Activity ({}):", status.recent_activity.len());
        for event in &status.recent_activity {
            let paths_part = if event.paths.is_empty() {
                String::new()
            } else {
                format!(" [{}]", event.paths.join(", "))
            };
            println!(
                "  - [{}] {}{}: {}",
                event.event_type.as_str(),
                event.client_name,
                paths_part,
                event.summary
            );
        }
    }

    Ok(())
}

async fn handle_lease(args: LeaseArgs, paths: RuntimePaths) -> Result<()> {
    let client = DaemonClient::new(paths);

    match args.action {
        LeaseAction::List {
            workspace,
            all,
            json,
        } => {
            let workspace_path = if all {
                None
            } else {
                let dir = match workspace {
                    Some(p) => p,
                    None => std::env::current_dir()?,
                };
                Some(
                    canonicalize_workspace_root(&dir)?
                        .to_string_lossy()
                        .to_string(),
                )
            };

            let payload = client
                .send_or_autostart(&IpcRequest::ListLeases(ListLeasesParams { workspace_path }))
                .await
                .context("failed to list leases")?;

            let IpcPayload::LeaseList(list) = payload else {
                bail!("unexpected response payload from daemon");
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }

            if list.leases.is_empty() {
                println!("No active file leases.");
            } else {
                for lease in &list.leases {
                    println!(
                        "{}  {:<28}  {:<9}  {:<16}  ttl={}s  {}",
                        lease.id,
                        lease.path_pattern,
                        lease.mode.as_str(),
                        lease.owner,
                        lease.expires_in_secs,
                        lease.intent
                    );
                }
            }
            Ok(())
        }
        LeaseAction::Unlock {
            lease_id,
            path,
            all,
            workspace,
        } => {
            if lease_id.is_none() && path.is_none() && !all {
                bail!("provide a <LEASE_ID>, --path <PATTERN>, or --all");
            }

            let workspace_path = if lease_id.is_some() {
                None
            } else {
                let dir = match workspace {
                    Some(p) => p,
                    None => std::env::current_dir()?,
                };
                Some(
                    canonicalize_workspace_root(&dir)?
                        .to_string_lossy()
                        .to_string(),
                )
            };

            let payload = client
                .send_or_autostart(&IpcRequest::UnlockLease(UnlockLeaseParams {
                    workspace_path,
                    lease_id,
                    path_pattern: path,
                    force_all: all,
                }))
                .await
                .context("failed to unlock leases")?;

            let IpcPayload::UnlockLease(res) = payload else {
                bail!("unexpected response payload from daemon");
            };

            println!("Unlocked {} lease(s).", res.unlocked_count);
            Ok(())
        }
    }
}
