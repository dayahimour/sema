//! Interactive Ratatui live terminal dashboard (`sema top`).

use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Table, TableState};
use sema_core::Result;
use sema_core::ipc::{
    IpcPayload, IpcRequest, UnlockLeaseParams, WorkspaceStatusParams, WorkspaceStatusResult,
};
use sema_daemon::DaemonClient;

/// Runs the interactive live terminal dashboard (`sema top`) until the user presses `q` or `Esc`.
pub async fn run_tui(daemon: DaemonClient, workspace_path: String) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = tui_loop(&mut terminal, &daemon, &workspace_path).await;

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    res
}

async fn tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    daemon: &DaemonClient,
    workspace_path: &str,
) -> Result<()> {
    let mut status = fetch_status(daemon, workspace_path).await.ok();
    let mut lease_state = TableState::default();
    let mut last_refresh = Instant::now();
    let mut flash_msg = String::new();

    loop {
        if let Some(ref st) = status {
            if st.active_leases.is_empty() {
                lease_state.select(None);
            } else if lease_state.selected().is_none()
                || lease_state
                    .selected()
                    .is_some_and(|i| i >= st.active_leases.len())
            {
                lease_state.select(Some(0));
            }
        }

        terminal.draw(|frame| {
            render_frame(
                frame,
                workspace_path,
                status.as_ref(),
                &mut lease_state,
                &flash_msg,
            );
        })?;

        if event::poll(Duration::from_millis(120))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('r') => {
                    status = fetch_status(daemon, workspace_path).await.ok();
                    last_refresh = Instant::now();
                    flash_msg = "Refreshed.".to_string();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(ref st) = status
                        && !st.active_leases.is_empty()
                    {
                        let next = lease_state
                            .selected()
                            .map_or(0, |i| (i + 1) % st.active_leases.len());
                        lease_state.select(Some(next));
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(ref st) = status
                        && !st.active_leases.is_empty()
                    {
                        let len = st.active_leases.len();
                        let prev = lease_state
                            .selected()
                            .map_or(0, |i| if i == 0 { len - 1 } else { i - 1 });
                        lease_state.select(Some(prev));
                    }
                }
                KeyCode::Char('u') => {
                    if let Some(ref st) = status
                        && let Some(idx) = lease_state.selected()
                        && let Some(lease) = st.active_leases.get(idx)
                    {
                        let _ = daemon
                            .send_or_autostart(&IpcRequest::UnlockLease(UnlockLeaseParams {
                                workspace_path: None,
                                lease_id: Some(lease.id.clone()),
                                path_pattern: None,
                                force_all: false,
                            }))
                            .await;
                        flash_msg = format!("Unlocked {}", lease.path_pattern);
                        status = fetch_status(daemon, workspace_path).await.ok();
                        last_refresh = Instant::now();
                    }
                }
                KeyCode::Char('U') => {
                    let _ = daemon
                        .send_or_autostart(&IpcRequest::UnlockLease(UnlockLeaseParams {
                            workspace_path: Some(workspace_path.to_string()),
                            lease_id: None,
                            path_pattern: None,
                            force_all: true,
                        }))
                        .await;
                    flash_msg = "Unlocked all workspace leases.".to_string();
                    status = fetch_status(daemon, workspace_path).await.ok();
                    last_refresh = Instant::now();
                }
                _ => {}
            }
        }

        if last_refresh.elapsed() >= Duration::from_secs(1) {
            status = fetch_status(daemon, workspace_path).await.ok();
            last_refresh = Instant::now();
        }
    }

    Ok(())
}

async fn fetch_status(
    daemon: &DaemonClient,
    workspace_path: &str,
) -> Result<WorkspaceStatusResult> {
    let payload = daemon
        .send_or_autostart(&IpcRequest::WorkspaceStatus(WorkspaceStatusParams {
            workspace_path: workspace_path.to_string(),
            include_recent_activity: 12,
            agent_id: None,
        }))
        .await?;
    match payload {
        IpcPayload::WorkspaceStatus(st) => Ok(st),
        _ => Err(sema_core::SemaError::Protocol(
            "unexpected status payload".to_string(),
        )),
    }
}

fn render_frame(
    frame: &mut ratatui::Frame<'_>,
    workspace_path: &str,
    status: Option<&WorkspaceStatusResult>,
    lease_state: &mut TableState,
    flash_msg: &str,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Percentage(45),
            Constraint::Min(8),
        ])
        .split(frame.area());

    // Header
    let header_text = Line::from(vec![
        Span::styled(
            " SEMA TOP ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  {workspace_path}  ")),
        Span::styled(
            "[↑/↓ select] [u unlock] [U unlock all] [r refresh] [q quit]",
            Style::default().fg(Color::DarkGray),
        ),
        if flash_msg.is_empty() {
            Span::raw("")
        } else {
            Span::styled(
                format!("  • {flash_msg}"),
                Style::default().fg(Color::Green),
            )
        },
    ]);
    frame.render_widget(
        Paragraph::new(header_text).block(Block::default().borders(Borders::ALL)),
        chunks[0],
    );

    let Some(st) = status else {
        frame.render_widget(
            Paragraph::new("Connecting to sema-daemon...")
                .block(Block::default().borders(Borders::ALL).title("Status")),
            chunks[1],
        );
        return;
    };

    // Gauges Row
    let gauge_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(34),
            Constraint::Percentage(33),
            Constraint::Percentage(33),
        ])
        .split(chunks[1]);

    let cpu_pct = u16::try_from(st.resources.cpu_percent.round() as i64)
        .unwrap_or(0)
        .min(100);
    let cpu_gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title("CPU"))
        .gauge_style(Style::default().fg(if cpu_pct >= 80 {
            Color::Red
        } else {
            Color::Cyan
        }))
        .percent(cpu_pct)
        .label(format!(
            "{:.1}% (load {:.2})",
            st.resources.cpu_percent, st.resources.load_avg_1m
        ));
    frame.render_widget(cpu_gauge, gauge_cols[0]);

    let ram_total = st.resources.ram_used_mb + st.resources.ram_free_mb;
    let ram_pct = (st.resources.ram_used_mb.saturating_mul(100))
        .checked_div(ram_total)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0)
        .min(100);
    let ram_gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title("RAM"))
        .gauge_style(Style::default().fg(if ram_pct >= 85 {
            Color::Red
        } else {
            Color::Green
        }))
        .percent(ram_pct)
        .label(format!(
            "{} / {} MiB (free {})",
            st.resources.ram_used_mb, ram_total, st.resources.ram_free_mb
        ));
    frame.render_widget(ram_gauge, gauge_cols[1]);

    let slot_pct = (u64::from(st.resources.heavy_slots_used).saturating_mul(100))
        .checked_div(u64::from(st.resources.heavy_slots_max))
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0)
        .min(100);
    let slot_gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title("Heavy Slots"))
        .gauge_style(Style::default().fg(if st.resources.can_run_heavy_job {
            Color::Green
        } else {
            Color::Yellow
        }))
        .percent(slot_pct)
        .label(format!(
            "{}/{} (open handoffs: {})",
            st.resources.heavy_slots_used,
            st.resources.heavy_slots_max,
            st.open_handoffs.len()
        ));
    frame.render_widget(slot_gauge, gauge_cols[2]);

    // Middle Row: Agents | Leases
    let mid_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(chunks[2]);
    render_agents_table(frame, st, mid_cols[0]);
    render_leases_table(frame, st, lease_state, mid_cols[1]);

    // Bottom Row: Jobs & Services | Activity
    let bot_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(chunks[3]);
    render_jobs_panel(frame, st, bot_cols[0]);
    render_activity_panel(frame, st, bot_cols[1]);
}

fn render_agents_table(frame: &mut ratatui::Frame<'_>, st: &WorkspaceStatusResult, area: Rect) {
    let rows: Vec<Row<'_>> = st
        .agents
        .iter()
        .map(|a| {
            Row::new(vec![
                Cell::from(a.display_name.clone()),
                Cell::from(a.task.clone().unwrap_or_else(|| "-".to_string())),
                Cell::from(format!("{}s", a.last_seen_secs_ago)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Min(12),
            Constraint::Length(6),
        ],
    )
    .header(
        Row::new(vec!["Agent", "Task", "Seen"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!("Active Agents ({})", st.agents.len())),
    );
    frame.render_widget(table, area);
}

fn render_leases_table(
    frame: &mut ratatui::Frame<'_>,
    st: &WorkspaceStatusResult,
    state: &mut TableState,
    area: Rect,
) {
    let rows: Vec<Row<'_>> = st
        .active_leases
        .iter()
        .map(|l| {
            Row::new(vec![
                Cell::from(l.path_pattern.clone()),
                Cell::from(l.owner.clone()),
                Cell::from(l.mode.as_str().to_string()),
                Cell::from(format!("{}s", l.expires_in_secs)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Min(18),
            Constraint::Length(15),
            Constraint::Length(10),
            Constraint::Length(7),
        ],
    )
    .header(
        Row::new(vec!["Pattern", "Owner", "Mode", "TTL"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!("Active Leases ({})", st.active_leases.len())),
    );
    frame.render_stateful_widget(table, area, state);
}

fn render_jobs_panel(frame: &mut ratatui::Frame<'_>, st: &WorkspaceStatusResult, area: Rect) {
    let mut lines = Vec::new();
    for j in &st.running_jobs {
        lines.push(Line::from(vec![
            Span::styled("[JOB] ", Style::default().fg(Color::Magenta)),
            Span::raw(format!("{} ({}s): {}", j.owner, j.running_secs, j.command)),
        ]));
    }
    for svc in &st.active_services {
        lines.push(Line::from(vec![
            Span::styled("[SVC] ", Style::default().fg(Color::Cyan)),
            Span::raw(format!("{} {:?}: {}", svc.owner, svc.ports, svc.command)),
        ]));
    }
    for w in &st.warnings {
        lines.push(Line::from(Span::styled(
            format!("! {w}"),
            Style::default().fg(Color::Red),
        )));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No active heavy jobs or dev services.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Jobs, Services & Warnings"),
        ),
        area,
    );
}

fn render_activity_panel(frame: &mut ratatui::Frame<'_>, st: &WorkspaceStatusResult, area: Rect) {
    let lines: Vec<Line<'_>> = st
        .recent_activity
        .iter()
        .take(12)
        .map(|ev| {
            let color = match ev.event_type {
                sema_core::EventType::Conflict => Color::Red,
                sema_core::EventType::Handoff => Color::Yellow,
                sema_core::EventType::Claim => Color::Cyan,
                sema_core::EventType::Release | sema_core::EventType::EditSummary => Color::Green,
                _ => Color::Gray,
            };
            Line::from(vec![
                Span::styled(
                    format!("[{}] ", ev.event_type.as_str()),
                    Style::default().fg(color),
                ),
                Span::raw(format!("{}: {}", ev.client_name, ev.summary)),
            ])
        })
        .collect();

    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("Recent Activity ({})", st.recent_activity.len())),
        ),
        area,
    );
}
