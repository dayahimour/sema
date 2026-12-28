//! Single Pure Rust binary (`sema`) entry point.

mod worktree;

use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sema_adapters::{
    ClientKind, InitOptions, detect_installed_clients, init_global_clients,
    init_workspace_with_bin, parse_hook_stdin,
};
use sema_core::ipc::{
    AcquireJobSlotParams, AcquireJobSlotResult, CheckEditHookParams, CheckExecHookParams,
    CreateHandoffParams, IpcPayload, IpcRequest, ListHandoffsParams, ListLeasesParams,
    PostEditHookParams, ReleaseJobSlotParams, ShowHandoffParams, UnlockLeaseParams,
    WorkspaceStatusParams,
};
use sema_core::paths::canonicalize_workspace_root;
use sema_core::{JobCategory, RuntimePaths, SemaConfig};
use sema_daemon::{DaemonClient, DaemonServer};
use sema_guard::run_in_process_group;
use sema_mcp::McpServer;
use sema_ui::{WebUiConfig, run_tui, run_web_ui};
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

    /// One-command setup: registers Sema MCP globally across all installed AI tools, configures the current repo, and starts the daemon.
    Setup(SetupArgs),

    /// Auto-configure project rules (AGENTS.md / CLAUDE.md / Cursor), MCP configs, and hooks.
    Init(InitArgs),

    /// Ultra-fast (<5ms) pre/post-tool enforcement hook handlers for host agents.
    Hook(HookArgs),

    /// Execute a heavy build/test command through the Sema resource guard and FIFO semaphore.
    Run(RunArgs),

    /// Show live workspace agents, active file leases, CPU/RAM resources, jobs, and activity.
    Status(StatusArgs),

    /// Create, inspect, list, or copy standardized cross-agent handoff snapshots.
    Handoff(HandoffArgs),

    /// Inspect or manually force-unlock active file leases.
    Lease(LeaseArgs),

    /// Launch the embedded local graphical Web UI strictly on 127.0.0.1.
    Ui(UiArgs),

    /// Launch the interactive Ratatui live terminal dashboard.
    Top(TopArgs),

    /// Manage optional sibling Git worktrees sharing the same Sema Resource Guard.
    Worktree(WorktreeArgs),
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliClient {
    Antigravity,
    ClaudeCode,
    Cursor,
    Codex,
    #[value(name = "opencode")]
    OpenCode,
    Windsurf,
    All,
}

#[derive(Debug, Args)]
struct SetupArgs {
    /// Explicit clients to configure (defaults to auto-detected installed clients).
    #[arg(long, value_enum, value_delimiter = ',')]
    clients: Vec<CliClient>,

    /// Only configure global user-level MCP/hook files; skip per-project rules.
    #[arg(long)]
    global_only: bool,

    /// Workspace directory override when also configuring project rules.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Skip wiring pre/post-tool enforcement hooks in Claude Code settings.
    #[arg(long)]
    no_hooks: bool,

    /// Skip creating `.sema.bak` backup copies before modifying existing files.
    #[arg(long)]
    no_backup: bool,
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Also register Sema globally in user-level configs for all installed AI tools.
    #[arg(long)]
    global: bool,

    /// Explicit clients to configure (defaults to auto-detected installed clients).
    #[arg(long, value_enum, value_delimiter = ',')]
    clients: Vec<CliClient>,

    /// Also create missing per-project client config files (`.mcp.json`, `CLAUDE.md`, `.cursor/*`, `opencode.json`, `.windsurfrules`).
    /// By default, `sema init` stays clean and only creates `.sema/config.toml` + `AGENTS.md` while updating client files that already exist.
    #[arg(long)]
    scaffold_all: bool,

    /// Skip wiring pre/post-tool enforcement hooks in `.claude/settings.json`.
    #[arg(long)]
    no_hooks: bool,

    /// Skip creating `.sema.bak` backup copies before modifying existing files.
    #[arg(long)]
    no_backup: bool,
}

#[derive(Debug, Args)]
struct HookArgs {
    #[command(subcommand)]
    action: HookAction,
}

#[derive(Debug, Subcommand)]
enum HookAction {
    /// Block edits to files exclusively leased by another agent (exits 2 when blocked).
    PreEdit {
        /// Target file path (or read from hook stdin JSON).
        #[arg(long)]
        file: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// Calling agent/client name.
        #[arg(long)]
        client: Option<String>,

        /// Calling agent ID if known.
        #[arg(long)]
        agent_id: Option<String>,

        /// Auto-claim a short lease when free and `agent_id` is supplied.
        #[arg(long)]
        auto_claim: bool,
    },
    /// Defer heavy shell commands when another build is active or CPU/RAM is overloaded.
    PreExec {
        /// Shell command string (or read from hook stdin JSON).
        #[arg(long)]
        command: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Log file modifications automatically into the shared workspace activity feed.
    PostEdit {
        /// Modified file path (or read from hook stdin JSON).
        #[arg(long)]
        file: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// Calling client name.
        #[arg(long, default_value = "claude-code")]
        client: String,
    },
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
struct HandoffArgs {
    #[command(subcommand)]
    action: HandoffAction,
}

#[derive(Debug, Subcommand)]
enum HandoffAction {
    /// Create a Git-enriched handoff snapshot and write `.sema/handoffs/latest.md`.
    Create {
        /// Short title for the handoff.
        #[arg(long)]
        title: String,

        /// Task objective.
        #[arg(long)]
        goal: String,

        /// Ready-to-execute prompt for the next agent.
        #[arg(long)]
        resume_prompt: String,

        /// Completed steps (repeat flag for multiple items).
        #[arg(long)]
        completed: Vec<String>,

        /// Remaining steps (repeat flag for multiple items).
        #[arg(long)]
        remaining: Vec<String>,

        /// Blockers or key decisions (repeat flag for multiple items).
        #[arg(long)]
        blocker: Vec<String>,

        /// Source client name.
        #[arg(long, default_value = "cli")]
        from: String,

        /// Preferred target client hint (e.g. antigravity, claude-code, cursor).
        #[arg(long)]
        to: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// List open (or all) handoffs in the workspace.
    List {
        /// Include already picked-up and archived handoffs.
        #[arg(long)]
        all: bool,

        /// Emit raw JSON output.
        #[arg(long)]
        json: bool,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Render a handoff (or latest open handoff) as Markdown.
    Show {
        /// Specific handoff ID (defaults to latest).
        handoff_id: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Copy a handoff's Markdown to the system clipboard (or stdout if unavailable).
    Copy {
        /// Specific handoff ID (defaults to latest).
        handoff_id: Option<String>,

        /// Workspace directory override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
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

        /// Unlock every active lease in the workspace.
        #[arg(long)]
        all: bool,

        /// Workspace directory (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliJobCategory {
    Build,
    Test,
    Docker,
    Custom,
}

impl From<CliJobCategory> for JobCategory {
    fn from(value: CliJobCategory) -> Self {
        match value {
            CliJobCategory::Build => Self::Build,
            CliJobCategory::Test => Self::Test,
            CliJobCategory::Docker => Self::Docker,
            CliJobCategory::Custom => Self::Custom,
        }
    }
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Category of the guarded job.
    #[arg(long, value_enum, default_value_t = CliJobCategory::Build)]
    category: CliJobCategory,

    /// Maximum seconds to wait in the FIFO queue before giving up.
    #[arg(long, default_value_t = 300)]
    timeout: u64,

    /// Fail immediately instead of waiting if a heavy slot is busy or CPU/RAM is overloaded.
    #[arg(long)]
    no_wait: bool,

    /// Workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Command and arguments to execute (pass after `--`).
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Debug, Args)]
struct UiArgs {
    /// Localhost port on 127.0.0.1 to bind the Web UI server.
    #[arg(long, default_value_t = 7742)]
    port: u16,

    /// Workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct TopArgs {
    /// Workspace directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct WorktreeArgs {
    #[command(subcommand)]
    action: WorktreeAction,
}

#[derive(Debug, Subcommand)]
enum WorktreeAction {
    /// Create a sibling Git worktree on branch `sema/<name>` sharing the same Resource Guard.
    Create {
        /// Short task name (e.g. `auth-refactor`).
        name: String,

        /// Base branch or commit (defaults to HEAD).
        #[arg(long)]
        base: Option<String>,

        /// Repository root override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// List active Git worktrees for this repository.
    List {
        /// Repository root override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Merge branch `sema/<name>` back into the current branch.
    Merge {
        /// Worktree task name.
        name: String,

        /// Automatically remove the worktree and branch after merging.
        #[arg(long)]
        delete: bool,

        /// Repository root override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Remove a managed sibling worktree and delete its branch.
    Remove {
        /// Worktree task name.
        name: String,

        /// Force removal even if the worktree has uncommitted changes.
        #[arg(long)]
        force: bool,

        /// Repository root override.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let paths = RuntimePaths::resolve().context("failed to resolve Sema runtime paths")?;

    match cli.command {
        Commands::Daemon(args) => {
            handle_daemon(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Mcp(args) => {
            handle_mcp(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Setup(args) => {
            handle_setup(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Init(args) => {
            handle_init(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Hook(args) => handle_hook(args, paths).await,
        Commands::Run(args) => handle_run(args, paths).await,
        Commands::Status(args) => {
            handle_status(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Handoff(args) => {
            handle_handoff(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Lease(args) => {
            handle_lease(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Ui(args) => {
            handle_ui(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Top(args) => {
            handle_top(args, paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Worktree(args) => {
            handle_worktree(args)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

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

fn resolve_workspace_arg(workspace: Option<PathBuf>) -> Result<PathBuf> {
    let dir = match workspace {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    Ok(canonicalize_workspace_root(&dir)?)
}

fn resolve_clients(cli_clients: Vec<CliClient>) -> Vec<ClientKind> {
    if cli_clients.is_empty() {
        detect_installed_clients()
    } else if cli_clients.iter().any(|c| matches!(c, CliClient::All)) {
        ClientKind::all()
    } else {
        cli_clients
            .into_iter()
            .filter_map(|c| match c {
                CliClient::Antigravity => Some(ClientKind::Antigravity),
                CliClient::ClaudeCode => Some(ClientKind::ClaudeCode),
                CliClient::Cursor => Some(ClientKind::Cursor),
                CliClient::Codex => Some(ClientKind::Codex),
                CliClient::OpenCode => Some(ClientKind::OpenCode),
                CliClient::Windsurf => Some(ClientKind::Windsurf),
                CliClient::All => None,
            })
            .collect()
    }
}

fn current_sema_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .unwrap_or_else(|| PathBuf::from("sema"))
}

fn print_init_report(header: &str, report: &sema_adapters::InitReport) {
    println!("{header}");
    for p in &report.created {
        println!("  + created   {}", p.display());
    }
    for p in &report.updated {
        println!("  ~ updated   {}", p.display());
    }
    for p in &report.backups {
        println!("  * backup    {}", p.display());
    }
    for p in &report.unchanged {
        println!("  = unchanged {}", p.display());
    }
}

async fn handle_setup(args: SetupArgs, paths: RuntimePaths) -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME environment variable is not set")?;
    let sema_bin = current_sema_bin();
    let clients = resolve_clients(args.clients);
    let opts = InitOptions {
        clients: clients.clone(),
        install_hooks: !args.no_hooks,
        create_backups: !args.no_backup,
        scaffold_missing_client_files: false,
    };

    let client_names: Vec<&str> = clients.iter().map(|c| c.as_str()).collect();
    println!("Sema binary: {}", sema_bin.display());
    println!("Detected/selected clients: {}", client_names.join(", "));
    println!();

    let global_report = init_global_clients(&home, &sema_bin, &opts)
        .context("failed to configure global MCP client settings")?;
    print_init_report("Global AI Tool Integrations:", &global_report);

    if !args.global_only {
        let should_init_project = args.workspace.is_some()
            || std::env::current_dir()
                .ok()
                .and_then(|d| canonicalize_workspace_root(&d).ok())
                .is_some_and(|root| root.join(".git").exists());

        if should_init_project {
            let root = resolve_workspace_arg(args.workspace)?;
            let bin_str = sema_bin.to_string_lossy().to_string();
            let ws_report = init_workspace_with_bin(&root, &bin_str, &opts)
                .context("failed to initialize Sema in current repository")?;
            println!();
            print_init_report(
                &format!("Project Workspace ({}):", root.display()),
                &ws_report,
            );
        }
    }

    // Ensure background daemon is up and ready immediately.
    let daemon = DaemonClient::new(paths.clone());
    if daemon.ping().await.is_err() {
        daemon
            .spawn_daemon()
            .await
            .context("failed to start sema-daemon")?;
    }
    println!();
    println!(
        "sema-daemon is running (socket: {}).",
        paths.socket_path.display()
    );
    println!("Restart or reload MCP in any already-open IDE/agent window to pick up `sema`.");
    Ok(())
}

fn handle_init(args: InitArgs) -> Result<()> {
    let root = resolve_workspace_arg(args.workspace)?;
    let explicit_clients = !args.clients.is_empty();
    let clients = resolve_clients(args.clients);
    let opts = InitOptions {
        clients: clients.clone(),
        install_hooks: !args.no_hooks,
        create_backups: !args.no_backup,
        scaffold_missing_client_files: args.scaffold_all || explicit_clients,
    };
    let sema_bin = current_sema_bin();
    let bin_str = sema_bin.to_string_lossy().to_string();

    let client_names: Vec<&str> = clients.iter().map(|c| c.as_str()).collect();
    println!("Clients configured: {}", client_names.join(", "));

    if args.global {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME environment variable is not set")?;
        let global_report = init_global_clients(&home, &sema_bin, &opts)
            .context("failed to configure global AI client settings")?;
        print_init_report("Global AI Tool Integrations:", &global_report);
        println!();
    }

    let report = init_workspace_with_bin(&root, &bin_str, &opts)
        .context("failed to initialize Sema in workspace")?;
    print_init_report(&format!("Initialized Sema in {}:", root.display()), &report);
    Ok(())
}

fn read_piped_stdin() -> String {
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let mut buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut buf);
    buf
}

async fn handle_hook(args: HookArgs, paths: RuntimePaths) -> Result<ExitCode> {
    let client = DaemonClient::new(paths);
    let stdin_raw = read_piped_stdin();
    let parsed = parse_hook_stdin(&stdin_raw);

    match args.action {
        HookAction::PreEdit {
            file,
            workspace,
            client: client_arg,
            agent_id,
            auto_claim,
        } => {
            let Some(file_path) = file.or(parsed.file_path) else {
                return Ok(ExitCode::SUCCESS);
            };
            let ws_path = match workspace.or_else(|| parsed.cwd.map(PathBuf::from)) {
                Some(p) => canonicalize_workspace_root(&p)?,
                None => resolve_workspace_arg(None)?,
            };

            let req = IpcRequest::CheckEditHook(CheckEditHookParams {
                workspace_path: ws_path.to_string_lossy().to_string(),
                file_path,
                agent_id,
                client_name: client_arg.or(parsed.client_name),
                worktree_path: None,
                auto_claim,
            });

            // Fail-open if daemon is not running so hooks never hang or break editing.
            match client.send(&req).await {
                Ok(IpcPayload::HookDecision(dec)) if !dec.allowed => {
                    if let Some(msg) = dec.message {
                        eprintln!("{msg}");
                    }
                    Ok(ExitCode::from(2))
                }
                _ => Ok(ExitCode::SUCCESS),
            }
        }
        HookAction::PreExec { command, workspace } => {
            let Some(cmd) = command.or(parsed.command) else {
                return Ok(ExitCode::SUCCESS);
            };
            let ws_path = match workspace.or_else(|| parsed.cwd.map(PathBuf::from)) {
                Some(p) => canonicalize_workspace_root(&p)?,
                None => resolve_workspace_arg(None)?,
            };

            let req = IpcRequest::CheckExecHook(CheckExecHookParams {
                workspace_path: ws_path.to_string_lossy().to_string(),
                command: cmd,
            });

            match client.send(&req).await {
                Ok(IpcPayload::HookDecision(dec)) if !dec.allowed => {
                    if let Some(msg) = dec.message {
                        eprintln!("{msg}");
                    }
                    Ok(ExitCode::from(2))
                }
                _ => Ok(ExitCode::SUCCESS),
            }
        }
        HookAction::PostEdit {
            file,
            workspace,
            client: client_name,
        } => {
            let Some(file_path) = file.or(parsed.file_path) else {
                return Ok(ExitCode::SUCCESS);
            };
            let ws_path = match workspace.or_else(|| parsed.cwd.map(PathBuf::from)) {
                Some(p) => canonicalize_workspace_root(&p)?,
                None => resolve_workspace_arg(None)?,
            };

            let req = IpcRequest::PostEditHook(PostEditHookParams {
                workspace_path: ws_path.to_string_lossy().to_string(),
                file_path,
                client_name: parsed.client_name.unwrap_or(client_name),
            });
            let _ = client.send(&req).await;
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn handle_handoff(args: HandoffArgs, paths: RuntimePaths) -> Result<()> {
    let client = DaemonClient::new(paths);

    match args.action {
        HandoffAction::Create {
            title,
            goal,
            resume_prompt,
            completed,
            remaining,
            blocker,
            from,
            to,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            let payload = client
                .send_or_autostart(&IpcRequest::CreateHandoff(CreateHandoffParams {
                    agent_id: None,
                    workspace_path: root.to_string_lossy().to_string(),
                    from_client: from,
                    title,
                    goal,
                    completed,
                    remaining,
                    blockers: blocker,
                    resume_prompt,
                    to_client_hint: to,
                    touched_files: Vec::new(),
                    release_my_leases: false,
                }))
                .await
                .context("failed to create handoff")?;

            let IpcPayload::CreateHandoff(res) = payload else {
                bail!("unexpected response payload from daemon");
            };

            println!("Created handoff: {}", res.handoff_id);
            if let Some(branch) = res.git_branch {
                let sha = res.git_commit.as_deref().unwrap_or("unknown");
                println!("  git:      {branch} @ {sha}");
            }
            println!("  markdown: {}", res.markdown_path);
            println!("  files:    {}", res.touched_files.len());
            Ok(())
        }
        HandoffAction::List {
            all,
            json,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            let payload = client
                .send_or_autostart(&IpcRequest::ListHandoffs(ListHandoffsParams {
                    workspace_path: root.to_string_lossy().to_string(),
                    include_all: all,
                }))
                .await
                .context("failed to list handoffs")?;

            let IpcPayload::ListHandoffs(res) = payload else {
                bail!("unexpected response payload from daemon");
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
                return Ok(());
            }

            if res.handoffs.is_empty() {
                println!("No handoffs found.");
            } else {
                for h in &res.handoffs {
                    println!(
                        "{}  [{:<9}]  from={:<14}  {}  — {}",
                        h.id,
                        h.status.as_str(),
                        h.from_client,
                        h.title,
                        h.goal
                    );
                }
            }
            Ok(())
        }
        HandoffAction::Show {
            handoff_id,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            let payload = client
                .send_or_autostart(&IpcRequest::ShowHandoff(ShowHandoffParams {
                    workspace_path: root.to_string_lossy().to_string(),
                    handoff_id,
                }))
                .await
                .context("failed to load handoff")?;

            let IpcPayload::ShowHandoff(res) = payload else {
                bail!("unexpected response payload from daemon");
            };
            print!("{}", res.markdown);
            Ok(())
        }
        HandoffAction::Copy {
            handoff_id,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            let payload = client
                .send_or_autostart(&IpcRequest::ShowHandoff(ShowHandoffParams {
                    workspace_path: root.to_string_lossy().to_string(),
                    handoff_id,
                }))
                .await
                .context("failed to load handoff")?;

            let IpcPayload::ShowHandoff(res) = payload else {
                bail!("unexpected response payload from daemon");
            };

            if copy_to_clipboard(&res.markdown) {
                println!("Copied handoff {} to clipboard.", res.handoff.id);
            } else {
                print!("{}", res.markdown);
            }
            Ok(())
        }
    }
}

fn copy_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];

    for &(bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

async fn handle_ui(args: UiArgs, paths: RuntimePaths) -> Result<()> {
    let root = resolve_workspace_arg(args.workspace)?;
    let client = DaemonClient::new(paths);
    run_web_ui(
        client,
        WebUiConfig {
            port: args.port,
            workspace_path: root.to_string_lossy().to_string(),
        },
    )
    .await
    .context("web UI exited with error")
}

async fn handle_top(args: TopArgs, paths: RuntimePaths) -> Result<()> {
    let root = resolve_workspace_arg(args.workspace)?;
    let client = DaemonClient::new(paths);
    run_tui(client, root.to_string_lossy().to_string())
        .await
        .context("terminal UI exited with error")
}

fn handle_worktree(args: WorktreeArgs) -> Result<()> {
    match args.action {
        WorktreeAction::Create {
            name,
            base,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            let wt_dir = worktree::create_worktree(&root, &name, base.as_deref())?;
            println!("Created isolated Git worktree: {}", wt_dir.display());
            println!("Branch: sema/{name}");
            println!(
                "Tip: Pass worktree_path=\"{}\" in register_agent; file leases are isolated per worktree while Resource Guard stays shared.",
                wt_dir.display()
            );
            Ok(())
        }
        WorktreeAction::List { workspace } => {
            let root = resolve_workspace_arg(workspace)?;
            let out = worktree::list_worktrees(&root)?;
            print!("{out}");
            Ok(())
        }
        WorktreeAction::Merge {
            name,
            delete,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            worktree::merge_worktree(&root, &name, delete)?;
            println!("Merged branch sema/{name} into current branch.");
            Ok(())
        }
        WorktreeAction::Remove {
            name,
            force,
            workspace,
        } => {
            let root = resolve_workspace_arg(workspace)?;
            worktree::remove_worktree(&root, &name, force)?;
            println!("Removed worktree '{name}'.");
            Ok(())
        }
    }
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
    init_logging(&paths, true);

    let canonical = resolve_workspace_arg(args.workspace)?;
    let client = DaemonClient::new(paths);

    let mut server = McpServer::new(client, canonical.to_string_lossy().to_string(), args.client);
    server
        .run_stdio()
        .await
        .context("MCP stdio server terminated with error")
}

async fn handle_run(args: RunArgs, paths: RuntimePaths) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("failed to determine current directory")?;
    let ws_dir = args.workspace.unwrap_or_else(|| cwd.clone());
    let canonical = canonicalize_workspace_root(&ws_dir)?;
    let cmd_display = args.command.join(" ");
    let client = DaemonClient::new(paths);

    let payload = client
        .send_or_autostart(&IpcRequest::AcquireJobSlot(AcquireJobSlotParams {
            agent_id: None,
            workspace_path: canonical.to_string_lossy().to_string(),
            command: cmd_display.clone(),
            category: args.category.into(),
            wait: !args.no_wait,
            wait_timeout_secs: args.timeout,
            pid: Some(std::process::id()),
            pgid: Some(std::process::id()),
        }))
        .await
        .context("failed to request heavy job slot from sema-daemon")?;

    let IpcPayload::AcquireJobSlot(result) = payload else {
        bail!("unexpected response payload from daemon");
    };

    let job_id = match result {
        AcquireJobSlotResult::Granted { job_id, .. } => job_id,
        AcquireJobSlotResult::Denied {
            reason,
            blocking_jobs,
            resources,
            advice,
            ..
        } => {
            eprintln!(
                "[sema] DEFERRED ({reason}): CPU {:.1}%, RAM free {} MiB, slots {}/{}",
                resources.cpu_percent,
                resources.ram_free_mb,
                resources.heavy_slots_used,
                resources.heavy_slots_max
            );
            for job in blocking_jobs {
                eprintln!(
                    "  blocking: {} running `{}` ({}s)",
                    job.owner, job.command, job.running_secs
                );
            }
            eprintln!("  advice: {advice}");
            return Ok(ExitCode::from(2));
        }
    };

    let run_result = run_in_process_group(&args.command, &cwd).await;

    let (exit_code, cancelled) = match &run_result {
        Ok((code, cancelled)) => (Some(*code), *cancelled),
        Err(_) => (Some(1), false),
    };

    let _ = client
        .send(&IpcRequest::ReleaseJobSlot(ReleaseJobSlotParams {
            job_id,
            exit_code,
            cancelled,
        }))
        .await;

    let (code, _) = run_result.with_context(|| format!("failed to execute `{cmd_display}`"))?;
    let clamped = u8::try_from(code.clamp(0, 255)).unwrap_or(1);
    Ok(ExitCode::from(clamped))
}

async fn handle_status(args: StatusArgs, paths: RuntimePaths) -> Result<()> {
    let canonical = resolve_workspace_arg(args.workspace)?;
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
        "Resources: CPU {:.1}% | RAM {} MiB used / {} MiB free | Swap {}/{} MiB | Load {:.2} | Slots {}/{} (can_run={})",
        status.resources.cpu_percent,
        status.resources.ram_used_mb,
        status.resources.ram_free_mb,
        status.resources.swap_used_mb,
        status.resources.swap_total_mb,
        status.resources.load_avg_1m,
        status.resources.heavy_slots_used,
        status.resources.heavy_slots_max,
        status.resources.can_run_heavy_job
    );

    if !status.warnings.is_empty() {
        println!();
        println!("Warnings ({}):", status.warnings.len());
        for w in &status.warnings {
            println!("  ! {w}");
        }
    }

    if !status.resources.untracked_heavy_processes.is_empty() {
        println!();
        println!(
            "Untracked Heavy Processes ({}):",
            status.resources.untracked_heavy_processes.len()
        );
        for proc in &status.resources.untracked_heavy_processes {
            println!(
                "  - pid={} {} | CPU {:.1}% | RAM {} MiB | {}",
                proc.pid, proc.name, proc.cpu_percent, proc.memory_mb, proc.command
            );
        }
    }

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

    if !status.open_handoffs.is_empty() {
        println!();
        println!("Open Handoffs ({}):", status.open_handoffs.len());
        for ho in &status.open_handoffs {
            println!(
                "  - {} | from: {:<14} | {}s ago | {}",
                ho.id, ho.from_client, ho.created_secs_ago, ho.title
            );
        }
    }

    if !status.running_jobs.is_empty() {
        println!();
        println!("Running Heavy Jobs ({}):", status.running_jobs.len());
        for job in &status.running_jobs {
            println!(
                "  - {} | {:<16} | [{}] {}s | {}",
                job.id, job.owner, job.category, job.running_secs, job.command
            );
        }
    }

    if !status.active_services.is_empty() {
        println!();
        println!("Active Services ({}):", status.active_services.len());
        for svc in &status.active_services {
            println!(
                "  - {} | {:<16} | ports {:?} | {}",
                svc.id, svc.owner, svc.ports, svc.command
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
                Some(
                    resolve_workspace_arg(workspace)?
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
                Some(
                    resolve_workspace_arg(workspace)?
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
