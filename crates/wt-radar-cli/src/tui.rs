//! Interactive `ratatui` + `crossterm` terminal dashboard for `wt-radar`.
//!
//! Exports pure `render_app(frame, &TuiState)` and `TuiState::handle_key` so all layout,
//! filtering, navigation, and detail rendering can be tested deterministically using
//! `ratatui::backend::TestBackend`.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use wt_radar_proto::{CollisionEvent, CollisionTier, IpcResponse, Severity, WorktreeState};

use crate::cli::TuiArgs;
use crate::engine::{open_default_engine, EngineBackend, ScanSnapshot};
use crate::ipc_server::IpcClient;
use crate::output::{severity_label, tier_label};

/// Currently focused pane in the split TUI layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Worktrees,
    Collisions,
}

/// High-level action produced by a keypress in `TuiState::handle_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiAction {
    None,
    Refresh,
    Quit,
}

/// Pure UI state rendered by `render_app`.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub repo_label: String,
    pub repo_hash: String,
    pub worktrees: Vec<WorktreeState>,
    pub collisions: Vec<CollisionEvent>,
    pub hub_connected: bool,
    pub rss_bytes: u64,
    pub degraded_ast: bool,
    pub scan_duration_ms: u64,
    pub active_pane: ActivePane,
    pub worktree_index: usize,
    pub collision_index: usize,
    pub severity_filter: Option<Severity>,
    pub status_message: String,
}

impl TuiState {
    /// Construct initial TUI state from a `ScanSnapshot`.
    pub fn from_snapshot(repo_label: String, snapshot: ScanSnapshot, hub_connected: bool) -> Self {
        let mut state = Self {
            repo_label,
            repo_hash: snapshot.repo_hash,
            worktrees: snapshot.worktrees,
            collisions: snapshot.collisions,
            hub_connected,
            rss_bytes: snapshot.rss_bytes,
            degraded_ast: snapshot.degraded_ast,
            scan_duration_ms: snapshot.scan_duration_ms,
            active_pane: ActivePane::Collisions,
            worktree_index: 0,
            collision_index: 0,
            severity_filter: None,
            status_message: "Ready".to_string(),
        };
        state.clamp_indices();
        state
    }

    /// Update state from a fresh `ScanSnapshot` while preserving cursor & filter selections.
    pub fn apply_snapshot(&mut self, snapshot: ScanSnapshot, hub_connected: bool) {
        self.repo_hash = snapshot.repo_hash;
        self.worktrees = snapshot.worktrees;
        self.collisions = snapshot.collisions;
        self.hub_connected = hub_connected;
        self.rss_bytes = snapshot.rss_bytes;
        self.degraded_ast = snapshot.degraded_ast;
        self.scan_duration_ms = snapshot.scan_duration_ms;
        self.clamp_indices();
    }

    /// Collisions currently visible under `severity_filter`.
    pub fn visible_collisions(&self) -> Vec<&CollisionEvent> {
        match self.severity_filter {
            Some(min) => self
                .collisions
                .iter()
                .filter(|c| c.severity >= min)
                .collect(),
            None => self.collisions.iter().collect(),
        }
    }

    /// Currently selected collision in the filtered collisions list.
    pub fn selected_collision(&self) -> Option<&CollisionEvent> {
        let visible = self.visible_collisions();
        visible.get(self.collision_index).copied()
    }

    /// Cycle severity filter: All -> Info -> Warn -> Block -> All.
    pub fn cycle_filter(&mut self) {
        self.severity_filter = match self.severity_filter {
            None => Some(Severity::Info),
            Some(Severity::Info) => Some(Severity::Warn),
            Some(Severity::Warn) => Some(Severity::Block),
            Some(Severity::Block) => None,
        };
        self.collision_index = 0;
        self.clamp_indices();
    }

    /// Handle a single keyboard event and return the resulting `TuiAction`.
    pub fn handle_key(&mut self, code: KeyCode) -> TuiAction {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => TuiAction::Quit,
            KeyCode::Char('r') => {
                self.status_message = "Refreshing...".to_string();
                TuiAction::Refresh
            }
            KeyCode::Char('f') => {
                self.cycle_filter();
                let filter_str = self
                    .severity_filter
                    .map(severity_label)
                    .unwrap_or("ALL");
                self.status_message = format!("Filter: {filter_str}");
                TuiAction::None
            }
            KeyCode::Tab => {
                self.active_pane = match self.active_pane {
                    ActivePane::Worktrees => ActivePane::Collisions,
                    ActivePane::Collisions => ActivePane::Worktrees,
                };
                TuiAction::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_down();
                TuiAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_up();
                TuiAction::None
            }
            _ => TuiAction::None,
        }
    }

    fn move_down(&mut self) {
        match self.active_pane {
            ActivePane::Worktrees => {
                if !self.worktrees.is_empty() {
                    self.worktree_index = (self.worktree_index + 1).min(self.worktrees.len() - 1);
                }
            }
            ActivePane::Collisions => {
                let len = self.visible_collisions().len();
                if len > 0 {
                    self.collision_index = (self.collision_index + 1).min(len - 1);
                }
            }
        }
    }

    fn move_up(&mut self) {
        match self.active_pane {
            ActivePane::Worktrees => {
                self.worktree_index = self.worktree_index.saturating_sub(1);
            }
            ActivePane::Collisions => {
                self.collision_index = self.collision_index.saturating_sub(1);
            }
        }
    }

    fn clamp_indices(&mut self) {
        if self.worktrees.is_empty() {
            self.worktree_index = 0;
        } else {
            self.worktree_index = self.worktree_index.min(self.worktrees.len() - 1);
        }
        let visible_len = self.visible_collisions().len();
        if visible_len == 0 {
            self.collision_index = 0;
        } else {
            self.collision_index = self.collision_index.min(visible_len - 1);
        }
    }
}

/// Pure rendering function for the entire TUI dashboard (directly testable via `TestBackend`).
pub fn render_app(frame: &mut Frame<'_>, state: &TuiState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(9),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], state);
    render_split_panes(frame, chunks[1], state);
    render_detail_inspector(frame, chunks[2], state);
    render_footer(frame, chunks[3], state);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let highest = state.collisions.iter().map(|c| c.severity).max();
    let badge_style = match highest {
        None => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        Some(Severity::Info) => Style::default().fg(Color::Cyan),
        Some(Severity::Warn) => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        Some(Severity::Block) => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    };
    let badge_text = if state.collisions.is_empty() {
        format!("wt:{} ✓", state.worktrees.len())
    } else {
        format!("wt:{} ⚡{}", state.worktrees.len(), state.collisions.len())
    };
    let hub_span = if state.hub_connected {
        Span::styled("Hub: Connected", Style::default().fg(Color::Green))
    } else {
        Span::styled("Hub: Local-only", Style::default().fg(Color::DarkGray))
    };
    let rss_mb = state.rss_bytes as f64 / (1024.0 * 1024.0);
    let filter_label = state.severity_filter.map(severity_label).unwrap_or("ALL");

    let line = Line::from(vec![
        Span::styled(
            " wt-radar ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  Repo: {}  |  ", state.repo_label)),
        Span::styled(badge_text, badge_style),
        Span::raw("  |  "),
        hub_span,
        Span::raw(format!(
            "  |  RSS: {rss_mb:.1} MB  |  Filter: {filter_label}"
        )),
    ]);

    let header = Paragraph::new(line)
        .block(Block::default().borders(Borders::ALL).title("Radar Status"));
    frame.render_widget(header, area);
}

fn render_split_panes(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);

    render_worktrees_pane(frame, panes[0], state);
    render_collisions_pane(frame, panes[1], state);
}

fn render_worktrees_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let is_active = state.active_pane == ActivePane::Worktrees;
    let border_style = if is_active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let items: Vec<ListItem<'_>> = if state.worktrees.is_empty() {
        vec![ListItem::new("No active worktrees")]
    } else {
        state
            .worktrees
            .iter()
            .map(|wt| {
                let branch = wt
                    .local_branch
                    .as_deref()
                    .unwrap_or(&wt.branch_hash[..wt.branch_hash.len().min(8)]);
                let actor = match &wt.agent_id {
                    Some(agent) => format!("{} ({})", wt.developer_id, agent),
                    None => wt.developer_id.clone(),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(&wt.worktree_id, Style::default().add_modifier(Modifier::BOLD)),
                    Span::raw(format!(" [{branch}] · {actor} · {} chg", wt.changes.len())),
                ]))
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(format!("Active Worktrees ({})", state.worktrees.len())),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default();
    if !state.worktrees.is_empty() {
        list_state.select(Some(state.worktree_index));
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_collisions_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let is_active = state.active_pane == ActivePane::Collisions;
    let border_style = if is_active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let visible = state.visible_collisions();
    let items: Vec<ListItem<'_>> = if visible.is_empty() {
        vec![ListItem::new(Span::styled(
            "✓ No collisions matching current filter",
            Style::default().fg(Color::Green),
        ))]
    } else {
        visible
            .iter()
            .map(|c| {
                let sev_style = severity_style(c.severity);
                let file = c
                    .local_path
                    .as_deref()
                    .unwrap_or(&c.path_hash[..c.path_hash.len().min(12)]);
                ListItem::new(Line::from(vec![
                    Span::styled(format!("[{}] ", severity_label(c.severity)), sev_style),
                    Span::styled(
                        format!("{} ", tier_label(c.tier)),
                        Style::default().fg(Color::Magenta),
                    ),
                    Span::raw(format!(
                        "{file} ({} ↔ {})",
                        c.local_worktree_id, c.remote_worktree_id
                    )),
                ]))
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(format!(
                    "Collisions ({}/{})",
                    visible.len(),
                    state.collisions.len()
                )),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default();
    if !visible.is_empty() {
        list_state.select(Some(state.collision_index));
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_detail_inspector(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let lines = if let Some(c) = state.selected_collision() {
        let file = c
            .local_path
            .as_deref()
            .unwrap_or(&c.path_hash);
        let ranges = if c.overlapping_ranges.is_empty() {
            "Whole file / path-level".to_string()
        } else {
            c.overlapping_ranges
                .iter()
                .map(|r| format!("L{}-L{}", r.start_line, r.end_line))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let symbols = if c.overlapping_symbol_hashes.is_empty() {
            "None".to_string()
        } else {
            c.overlapping_symbol_hashes
                .iter()
                .take(4)
                .map(|h| &h[..h.len().min(12)])
                .collect::<Vec<_>>()
                .join(", ")
        };
        let peer_actor = match &c.remote_agent_id {
            Some(agent) => format!("{} (agent: {})", c.remote_developer_id, agent),
            None => c.remote_developer_id.clone(),
        };
        let action = recommended_action(c);

        vec![
            Line::from(vec![
                Span::styled("File: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(file),
                Span::raw("   "),
                Span::styled("Tier: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(format!("{} ({})", tier_label(c.tier), c.tier)),
                Span::raw("   "),
                Span::styled("Severity: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(severity_label(c.severity), severity_style(c.severity)),
            ]),
            Line::from(vec![
                Span::styled("Worktrees: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(format!(
                    "{} ↔ {}  |  Peer: {}",
                    c.local_worktree_id, c.remote_worktree_id, peer_actor
                )),
            ]),
            Line::from(vec![
                Span::styled(
                    "Line Ranges: ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(ranges),
                Span::raw("   "),
                Span::styled(
                    "AST Symbol Hashes: ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(symbols),
            ]),
            Line::from(vec![
                Span::styled("Summary: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(&c.summary),
            ]),
            Line::from(vec![
                Span::styled(
                    "Recommended Action: ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(action, severity_style(c.severity)),
            ]),
        ]
    } else {
        vec![Line::from(
            "Select a collision to inspect tier, overlapping line ranges, AST symbol hashes, and recommended action.",
        )]
    };

    let detail = Paragraph::new(lines)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Collision Detail Inspector"),
        );
    frame.render_widget(detail, area);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(
            " j/k: navigate | Tab: switch pane | f: filter severity | r: refresh | q: quit ",
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw("  "),
        Span::styled(&state.status_message, Style::default().fg(Color::Cyan)),
    ]));
    frame.render_widget(footer, area);
}

fn severity_style(severity: Severity) -> Style {
    match severity {
        Severity::Info => Style::default().fg(Color::Cyan),
        Severity::Warn => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        Severity::Block => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    }
}

/// Human & agent recommended remediation text for a collision event.
pub fn recommended_action(collision: &CollisionEvent) -> &'static str {
    match (collision.severity, collision.tier) {
        (Severity::Block, CollisionTier::Tier4CriticalAsset) => {
            "BLOCK: Protected critical asset is concurrently modified. Coordinate or wait for peer merge before editing."
        }
        (Severity::Block, _) => {
            "BLOCK: High-risk collision detected. Pause edits and coordinate with the peer worktree."
        }
        (Severity::Warn, CollisionTier::Tier3AstSemantic) => {
            "WARN: Semantic AST symbol overlap detected. Review peer signature/reference changes before modifying."
        }
        (Severity::Warn, _) => {
            "WARN: Overlapping diff hunks detected. Coordinate line changes or rebase before continuing."
        }
        (Severity::Info, _) => {
            "INFO: Same file touched in another worktree on disjoint lines. Safe to proceed with awareness."
        }
    }
}

/// Fetch snapshot from running daemon IPC if available, falling back to direct engine scan.
async fn fetch_tui_snapshot(
    engine: &Arc<dyn EngineBackend>,
    ipc_client: &IpcClient,
) -> (ScanSnapshot, bool) {
    if let Ok(IpcResponse::Status {
        active_worktrees,
        active_collisions,
        hub_connected,
        rss_bytes,
        ..
    }) = ipc_client.get_status(None).await
    {
        return (
            ScanSnapshot {
                repo_hash: engine.repo_hash().to_string(),
                worktrees: active_worktrees,
                collisions: active_collisions,
                degraded_ast: false,
                scan_duration_ms: 0,
                rss_bytes,
            },
            hub_connected,
        );
    }

    let snap = engine.scan_once().unwrap_or(ScanSnapshot {
        repo_hash: engine.repo_hash().to_string(),
        worktrees: Vec::new(),
        collisions: Vec::new(),
        degraded_ast: false,
        scan_duration_ms: 0,
        rss_bytes: 0,
    });
    (snap, false)
}

/// Launch interactive TUI terminal session.
pub async fn run_tui(args: TuiArgs) -> Result<()> {
    let target_dir = args
        .path
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
    let engine = open_default_engine(&target_dir)?;
    let ipc_client = IpcClient::new(args.socket);
    let repo_label = engine
        .repo_root()
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| engine.repo_root().display().to_string());

    let (initial_snap, hub_connected) = fetch_tui_snapshot(&engine, &ipc_client).await;
    let mut state = TuiState::from_snapshot(repo_label, initial_snap, hub_connected);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let run_result = run_tui_loop(&mut terminal, &mut state, &engine, &ipc_client).await;

    // Always restore terminal state cleanly.
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    run_result
}

async fn run_tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut TuiState,
    engine: &Arc<dyn EngineBackend>,
    ipc_client: &IpcClient,
) -> Result<()> {
    let mut tick_count: u64 = 0;

    loop {
        terminal.draw(|frame| render_app(frame, state))?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    match state.handle_key(key.code) {
                        TuiAction::Quit => break,
                        TuiAction::Refresh => {
                            let (snap, hub_conn) = fetch_tui_snapshot(engine, ipc_client).await;
                            state.apply_snapshot(snap, hub_conn);
                            state.status_message = "Refreshed".to_string();
                        }
                        TuiAction::None => {}
                    }
                }
            }
        } else {
            tick_count = tick_count.wrapping_add(1);
            if tick_count % 10 == 0 {
                let (snap, hub_conn) = fetch_tui_snapshot(engine, ipc_client).await;
                state.apply_snapshot(snap, hub_conn);
            }
        }
    }

    Ok(())
}

