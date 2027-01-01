use anyhow::Result;
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{prelude::*, widgets::*};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::time::Instant;

use crate::agent::hook_status::{self, HookState};
use crate::agent::{self, AgentOperations};
use crate::config::{GlobalConfig, MergedConfig, ProjectConfig, ThemeConfig, WorkflowPlugin};
use crate::core::input::{delivery_needle, pane_shows, submit_message};
use crate::db::{Database, PhaseStatus, Task, TaskStatus, TransitionRequest};
use crate::git::{
    self, GitOperations, GitProviderOperations, PullRequestState, RealGitHubOps, RealGitOps,
};
use crate::skills;
use crate::tmux::{
    self, pane_tail, InputConfig, InputError, PaneInput, PaneInputSink, RealTmuxOps, TmuxOperations,
};
use crate::AppMode;

use super::board::BoardState;
use super::config_editor::{ConfigEditor, EditorAction, FieldKind};
use super::file_browser::{self, FileBrowser};
use super::help;
use super::shell_popup::{self, ShellPopup};
use super::text_input::TextInput;
use super::theme::TuiStyles;
use super::wizard::{PickOption, WizardState, WizardStep};

#[path = "task_resources.rs"]
mod task_resources;
use task_resources::*;

/// Helper to convert hex color string to ratatui Color
fn hex_to_color(hex: &str) -> Color {
    ThemeConfig::parse_hex(hex)
        .map(|(r, g, b)| Color::Rgb(r, g, b))
        .unwrap_or(Color::White)
}

/// The footer while the cursor is on an epic — its card or its lane header. An
/// epic only researches and splits, so the phase keys are not offered.
const EPIC_FOOTER: &str =
    "[o] new  [Enter] open  ·  [R] research  [s] split  [z] collapse  ·  [x] delete  [?] help  [q] quit";

/// On a workspace board, advertise `F` (sync the repos) beside `[?] help`.
///
/// Only there: a workspace is where repos drift apart one by one, and a
/// single-repo footer has no width to spare for a key used once a day.
fn with_sync_hint(text: &str, workspace: bool) -> String {
    if workspace {
        text.replacen("[?] help", "[F] sync  [?] help", 1)
    } else {
        text.to_string()
    }
}

/// The kind of sidebar row the cursor is on, as far as the footer cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarRow {
    Project,
    Workspace,
    Repo,
}

impl SidebarRow {
    fn of(kind: Option<&ProjectKind>) -> Self {
        match kind {
            Some(ProjectKind::Workspace) => SidebarRow::Workspace,
            Some(ProjectKind::Repo(_)) => SidebarRow::Repo,
            Some(ProjectKind::Project) | None => SidebarRow::Project,
        }
    }
}

/// The footer while the sidebar has focus. A workspace's rows offer the keys
/// that edit its repository list — only the ones that act on that row: `a`
/// on the header and on a repo, `x`/`J` on a repo. `[E] active task` gives
/// way on those rows to keep the line short; `?` still lists it.
fn sidebar_footer_text(row: SidebarRow) -> &'static str {
    match row {
        SidebarRow::Project => {
            "[j/k] navigate  [Enter] board  [E] active task  [L] log  ·  [e] hide  [?] help  [q] quit"
        }
        SidebarRow::Workspace => {
            "[j/k] navigate  [z] fold  [L] log  ·  [a] add repo  ·  [e] hide  [?] help  [q] quit"
        }
        SidebarRow::Repo => {
            "[j/k] navigate  [z] fold  [L] log  ·  [a] add repo  [x] remove  [J] join  ·  [e] hide  [?] help  [q] quit"
        }
    }
}

/// Whether the workspace at `path` shows its repository rows: the user's
/// choice this session, else expanded only when it is the anchor (the
/// workspace last opened explicitly).
fn workspace_expanded(path: &str, anchor: Option<&str>, folds: &HashMap<String, bool>) -> bool {
    folds.get(path).copied().unwrap_or(anchor == Some(path))
}

/// The sidebar rows on screen: every row but the repository rows of a
/// folded workspace.
fn visible_sidebar_rows(
    all: &[ProjectInfo],
    anchor: Option<&str>,
    folds: &HashMap<String, bool>,
) -> Vec<ProjectInfo> {
    all.iter()
        .filter(|p| {
            !matches!(p.kind, ProjectKind::Repo(_)) || workspace_expanded(&p.path, anchor, folds)
        })
        .cloned()
        .collect()
}

/// How many repository rows the workspace at `path` has, folded or not.
fn repo_count(all: &[ProjectInfo], path: &str) -> usize {
    all.iter()
        .filter(|p| p.path == path && matches!(p.kind, ProjectKind::Repo(_)))
        .count()
}

/// The row for `(path, kind)`, or — when that is a folded repository row —
/// its workspace's header.
fn sidebar_row_index(rows: &[ProjectInfo], path: &str, kind: &ProjectKind) -> Option<usize> {
    rows.iter()
        .position(|p| p.path == path && &p.kind == kind)
        .or_else(|| {
            rows.iter()
                .position(|p| p.path == path && p.kind == ProjectKind::Workspace)
        })
}

/// How many commits `L` shows for a repository.
const REPO_HISTORY_COMMITS: usize = 20;

/// A piece of one `git log --oneline --decorate` line, for colouring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryPart {
    Hash,
    Refs,
    Subject,
}

/// Split `abc1234 (HEAD -> main, tag: v1) subject` into hash, ref names and
/// subject. The ref group is only recognised directly after the hash, so a
/// subject that merely contains parentheses stays one piece. Concatenating the
/// parts gives back the line.
fn history_line_parts(line: &str) -> Vec<(HistoryPart, &str)> {
    let Some(space) = line.find(' ') else {
        return vec![(HistoryPart::Hash, line)];
    };
    let (hash, rest) = line.split_at(space);
    let mut parts = vec![(HistoryPart::Hash, hash)];
    if rest.starts_with(" (") {
        if let Some(close) = rest.find(") ").map(|i| i + 1).or_else(|| {
            rest.ends_with(')').then_some(rest.len())
        }) {
            let (refs, subject) = rest.split_at(close);
            parts.push((HistoryPart::Refs, refs));
            if !subject.is_empty() {
                parts.push((HistoryPart::Subject, subject));
            }
            return parts;
        }
    }
    parts.push((HistoryPart::Subject, rest));
    parts
}

/// The repository whose history `L` shows for a project-list row: the
/// project itself, a workspace repo beneath its workspace, or a workspace
/// directory only when it is itself the top of a git repository (not merely
/// inside one, which would show an unrelated parent's history).
fn history_repo_dir(project: &ProjectInfo) -> Option<PathBuf> {
    let root = PathBuf::from(&project.path);
    match &project.kind {
        ProjectKind::Project => Some(root),
        ProjectKind::Repo(rel) => Some(root.join(rel)),
        ProjectKind::Workspace => crate::git::is_git_toplevel(&root).then_some(root),
    }
}

/// Build footer help text based on current UI state
fn build_footer_text(
    wizard_step: Option<WizardStep>,
    sidebar_focused: bool,
    selected_column: usize,
    has_cyclic_plugin: bool,
    fullscreen_on_enter: bool,
    workspace: bool,
) -> String {
    // Only the column-specific actions plus the two universal ones; the `?`
    // overlay carries the full list. One line has to survive a narrow terminal,
    // and a truncated footer silently hides whatever comes last.
    match wizard_step {
        None => {
            let text = if sidebar_focused {
                sidebar_footer_text(SidebarRow::Project).to_string()
            } else {
                let fullscreen = if fullscreen_on_enter {
                    ""
                } else {
                    "  [C-f] fullscreen"
                };
                match selected_column {
                    0 => "[o] new  [Enter] edit  [d] diff  ·  [m] plan  [M] run  [R] research  ·  [?] help  [q] quit".to_string(),
                    1 => format!("[o] new  [Enter] open{fullscreen}  [d] diff  ·  [m] run  ·  [?] help  [q] quit"),
                    2 => format!("[o] new  [Enter] open{fullscreen}  [d] diff  ·  [r] back  [m] move  ·  [?] help  [q] quit"),
                    3 if has_cyclic_plugin => format!(
                        "[o] new  [Enter] open{fullscreen}  ·  [r] resume  [p] next phase  [m] done  ·  [?] help  [q] quit"
                    ),
                    3 => format!("[o] new  [Enter] open{fullscreen}  [d] diff  ·  [r] back  [m] move  ·  [?] help  [q] quit"),
                    _ => "[o] new  [Enter] open  [x] archive  [X] archive all  ·  [?] help  [q] quit".to_string(),
                }
            };
            with_sync_hint(&text, workspace)
        }
        // Every step advertises how to leave it in both directions. `Esc` is
        // the back key now, and only cancels from the first step — which is
        // why the first step says "cancel" and the others say "back".
        Some(WizardStep::Title) => {
            " Enter task title...  [Enter] next  [C-s] save  [Esc] cancel ".to_string()
        }
        Some(WizardStep::Epic)
        | Some(WizardStep::Repo)
        | Some(WizardStep::Agent)
        | Some(WizardStep::Profile)
        | Some(WizardStep::Plugin) => {
            " [j/k] select  [/] filter  [Enter] next  [S-Tab] back  [C-s] save  [Esc] cancel "
                .to_string()
        }
        Some(WizardStep::Prompt) => {
            " [#] files  [/] skills  [!] tasks  ·  [\\+Enter] newline  [S-Tab] back  [Enter] save  [Esc] cancel "
                .to_string()
        }
    }
}

/// Turn the existing contextual help string into modern keycap/value spans.
/// Keeping `build_footer_text` as the source preserves its tested behavior.
fn styled_footer(text: &str, styles: TuiStyles) -> Line<'static> {
    let mut spans = Vec::new();
    let mut rest = text.trim();
    while let Some(open) = rest.find('[') {
        if open > 0 {
            spans.push(Span::styled(rest[..open].to_string(), styles.muted()));
        }
        let Some(close) = rest[open..].find(']') else {
            spans.push(Span::styled(rest[open..].to_string(), styles.muted()));
            rest = "";
            break;
        };
        let end = open + close + 1;
        spans.push(Span::styled(rest[open..end].to_string(), styles.keycap()));
        rest = &rest[end..];
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), styles.muted()));
    }
    Line::from(spans)
}

fn visible_column_range(selected: usize, width: u16) -> std::ops::Range<usize> {
    let visible = if width >= 140 {
        5
    } else if width >= 96 {
        3
    } else {
        2
    };
    let start = selected
        .saturating_sub(visible / 2)
        .min(5usize.saturating_sub(visible));
    start..start + visible
}

/// Terminal cells are typically about twice as tall as they are wide, so a
/// card needs roughly half as many rows as columns to look visually square.
/// Bounds keep narrow cards usable and very wide cards from dominating the board.
/// How a card shows its dependencies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CardDeps {
    /// Backlog task whose dependencies are not all in Review/Done (`⊘`).
    blocked: bool,
    /// Unfinished dependencies (`⧖N`).
    waits_on: usize,
    /// Tasks this one holds up (`⇢N`).
    blocks: usize,
    /// How the card relates to the selected one, if at all.
    highlight: Option<crate::tui::dep_graph::DepRole>,
}

fn card_height_for_width(card_width: u16) -> u16 {
    (card_width / 2).clamp(6, 12)
}

/// A row of the lane stack the viewport may start at: a lane's header, or the
/// top of one of its card rows (or its "No tasks" line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneStop {
    pub(crate) row: i64,
    pub(crate) lane: usize,
    pub(crate) is_header: bool,
}

/// Where the lane stack starts, and which lane's header is pinned at the top
/// of the viewport. Returns `(offset, pinned)`: `offset` is the stack row drawn
/// at the first content row — viewport row 0 when nothing is pinned, row 1
/// when a header is.
///
/// The stack only ever starts at a stop, so the top row is never a card cut
/// in half (which would leave a blank band). The earliest stop that still
/// keeps the cursor (`sel_top`, `sel_height` rows) on screen wins, so a board
/// that fits starts at row 0 and leftover rows go to the bottom. Starting
/// inside a lane's body pins that lane's header, so the epic stays named
/// while its cards scroll.
pub(crate) fn lane_scroll(
    stops: &[LaneStop],
    sel_top: i64,
    sel_height: i64,
    view_h: i64,
) -> (i64, Option<usize>) {
    let can_pin = view_h > 1;
    for stop in stops.iter().filter(|s| s.row <= sel_top) {
        if !stop.is_header && !can_pin {
            continue;
        }
        let avail = if stop.is_header { view_h } else { view_h - 1 };
        if sel_top + sel_height - stop.row <= avail {
            return (stop.row, (!stop.is_header).then_some(stop.lane));
        }
    }
    // The cursor is taller than the view: start at it.
    match stops.iter().rev().find(|s| s.row <= sel_top) {
        Some(stop) if !stop.is_header && can_pin => (stop.row, Some(stop.lane)),
        Some(stop) => (stop.row, None),
        None => (sel_top.max(0), None),
    }
}

fn board_scrollbar_metrics(
    total_items: usize,
    visible_items: usize,
    scroll_offset: usize,
    track_height: usize,
) -> Option<(usize, usize)> {
    if track_height == 0 || total_items <= visible_items || visible_items == 0 {
        return None;
    }

    let min_thumb_height = track_height.min(2);
    let thumb_height = (visible_items * track_height / total_items)
        .max(min_thumb_height)
        .min(track_height);
    let max_thumb_pos = track_height.saturating_sub(thumb_height);
    let max_scroll_offset = total_items.saturating_sub(visible_items);
    let thumb_pos = scroll_offset.min(max_scroll_offset) * max_thumb_pos / max_scroll_offset;

    Some((thumb_pos, thumb_height))
}

type Terminal = ratatui::Terminal<AppBackend>;

/// Backend abstraction: real CrosstermBackend in production, TestBackend in tests.
enum AppBackend {
    Crossterm(CrosstermBackend<Stdout>),
    #[cfg(feature = "test-mocks")]
    Test(ratatui::backend::TestBackend),
}

impl ratatui::backend::Backend for AppBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        match self {
            Self::Crossterm(b) => b.draw(content),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.draw(content).map_err(io::Error::other),
        }
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.hide_cursor(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.hide_cursor().map_err(io::Error::other),
        }
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.show_cursor(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.show_cursor().map_err(io::Error::other),
        }
    }

    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        match self {
            Self::Crossterm(b) => b.get_cursor_position(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.get_cursor_position().map_err(io::Error::other),
        }
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.set_cursor_position(position),
            // TestBackend's set_cursor_position is also generic, so just forward
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.set_cursor_position(position).map_err(io::Error::other),
        }
    }

    fn clear(&mut self) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.clear(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.clear().map_err(io::Error::other),
        }
    }

    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.clear_region(clear_type),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.clear_region(clear_type).map_err(io::Error::other),
        }
    }

    fn size(&self) -> io::Result<ratatui::layout::Size> {
        match self {
            Self::Crossterm(b) => b.size(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.size().map_err(io::Error::other),
        }
    }

    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        match self {
            Self::Crossterm(b) => b.window_size(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.window_size().map_err(io::Error::other),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Crossterm(b) => b.flush(),
            #[cfg(feature = "test-mocks")]
            Self::Test(b) => b.flush().map_err(io::Error::other),
        }
    }
}

/// Shell popup dimensions - used for both rendering and tmux window sizing
/// Horizontal breathing room inside the task wizard, in cells per side.
///
/// Without it a wrapped prompt line starts hard against the left border and
/// every line ends hard against the right one. The literals below therefore
/// carry no leading spaces of their own — the padding is the only indent, so
/// wrapped continuation rows line up with the row they came from.
const WIZARD_PADDING: u16 = 2;

/// Longest task title the wizard accepts.
///
/// Not a database limit — the board draws a title on one card line, and a title
/// long enough to be truncated everywhere it appears is not a useful name.
const MAX_TASK_TITLE_CHARS: usize = 120;

const SHELL_POPUP_WIDTH: u16 = 128; // Total width including borders
const SHELL_POPUP_CONTENT_WIDTH: u16 = 126; // Content width (SHELL_POPUP_WIDTH - 2 for borders)
const SHELL_POPUP_HEIGHT_PERCENT: u16 = 75; // Percentage of terminal height

/// Application state (separate from terminal for borrow checker)
struct AppState {
    mode: AppMode,
    flags: crate::FeatureFlags,
    should_quit: bool,
    board: BoardState,
    /// The task creation / edit wizard, open or not. `Some` *is* the input
    /// mode: there is no second flag that could disagree with it.
    wizard: Option<WizardState>,
    /// The config editor, open or not. See `tui::config_editor`.
    config_editor: Option<ConfigEditor>,
    /// The `?` overlay's scroll offset, when it is open. See `tui::help`.
    help_scroll: Option<usize>,
    /// The furthest the overlay can actually scroll, recorded by the renderer
    /// because only it knows how many rows fit.
    ///
    /// Without it the handler clamps to the *table* length instead, so `C-g`
    /// parks the offset far past the last screenful and the next `C-u` moves
    /// nothing — which reads exactly like a broken scroll.
    help_max_scroll: Cell<usize>,
    /// Cards that fit in the board viewport, written by `draw_board` because
    /// only it knows the height; read by PageUp/PageDown on the board.
    board_page_rows: Cell<usize>,
    /// Scroll offset of the project list (board sidebar, dashboard list),
    /// written back by the renderer because only it knows how many rows fit.
    ///
    /// Carrying it between frames keeps the viewport sticky: moving up from
    /// the bottom moves the cursor, not the view. The two lists are never
    /// drawn in the same frame; a stale offset after switching is corrected
    /// by ratatui to keep the selection visible.
    project_list_offset: Cell<usize>,
    /// The agent the open wizard's plugin list was filtered by, so a change on
    /// the agent step can rebuild it and nothing else has to.
    plugins_filtered_for: Option<String>,
    db: Option<Database>,
    #[allow(dead_code)]
    global_db: Database,
    config: MergedConfig,
    project_path: Option<PathBuf>,
    project_name: String,
    tmux_project_name: String,
    available_agents: Vec<agent::Agent>,
    // Tmux operations (injectable for testing)
    tmux_ops: Arc<dyn TmuxOperations>,
    // Popup keystrokes go here, never straight to tmux: enqueueing is the only
    // thing the input thread is allowed to do with a key. See `tmux::input`.
    input_sink: Arc<dyn PaneInputSink>,
    // Git operations (injectable for testing)
    git_ops: Arc<dyn git::GitOperations>,
    // Git provider operations (injectable for testing)
    git_provider_ops: Arc<dyn GitProviderOperations>,
    // Agent registry (injectable for testing)
    agent_registry: Arc<dyn agent::AgentRegistry>,
    // Sidebar
    sidebar_visible: bool,
    sidebar_focused: bool,
    /// The sidebar's visible rows: `sidebar_all` with folded workspaces'
    /// repository rows left out. Every index into the sidebar is into this.
    projects: Vec<ProjectInfo>,
    selected_project: usize,
    /// Every row the last `refresh_projects` discovered, folded or not.
    /// Empty when `projects` was built by hand (tests): folding is then off.
    sidebar_all: Vec<ProjectInfo>,
    /// Folds the user chose this session, by workspace path (true = expanded).
    sidebar_folds: HashMap<String, bool>,
    /// The workspace last opened explicitly; it is expanded unless the user
    /// folded it. Passing a header with `j`/`k` does not move it, so the list
    /// does not shift under the cursor.
    sidebar_anchor: Option<String>,
    // Dashboard state
    show_project_list: bool,
    // Task shell popup
    shell_popup: Option<ShellPopup>,
    // File search dropdown
    file_search: Option<FileSearchState>,
    // Skill search dropdown
    skill_search: Option<SkillSearchState>,
    // Task reference search dropdown
    task_ref_search: Option<TaskRefSearchState>,
    // Task search popup
    task_search: Option<TaskSearchState>,
    // PR creation confirmation popup
    pr_confirm_popup: Option<PrConfirmPopup>,
    // Git diff popup
    diff_popup: Option<DiffPopup>,
    // `b`: the repo's files, read-only
    file_browser: Option<FileBrowser>,
    // Channel for receiving PR description generation results
    pr_generation_rx: Option<mpsc::Receiver<(String, String)>>,
    /// Starts dictation recordings (injectable for testing). See `crate::voice`.
    voice_engine: Arc<dyn crate::voice::VoiceEngine>,
    /// Watches Space presses in the wizard for the autorepeat of a held key.
    voice_hold: crate::voice::hold::HoldDetector,
    /// The dictation in progress, recording or transcribing.
    voice: Option<VoiceSession>,
    // PR creation status popup
    pr_status_popup: Option<PrStatusPopup>,
    // Channel for receiving PR creation results
    pr_creation_rx: Option<mpsc::Receiver<PrResult>>,
    // Confirmation popup for moving to Done with open PR
    done_confirm_popup: Option<DoneConfirmPopup>,
    // Confirmation popup for moving task when phase is incomplete
    move_confirm_popup: Option<MoveConfirmPopup>,
    // Flag to skip move confirmation (set after user confirms popup)
    skip_move_confirm: bool,
    // Confirmation popup for deleting a task
    delete_confirm_popup: Option<DeleteConfirmPopup>,
    // Confirmation popup for archiving Done tasks
    archive_confirm_popup: Option<ArchiveConfirmPopup>,
    // Confirmation popup for asking if user wants to create PR when moving to Review
    review_confirm_popup: Option<ReviewConfirmPopup>,
    // Trust-on-first-use confirmation popup
    trust_confirm_popup: Option<TrustConfirmPopup>,
    /// `J` on a workspace's repo row: join that repository's own board into it.
    join_confirm_popup: Option<JoinConfirmPopup>,
    /// Dashboard `n` in a directory that is not a git repository.
    init_repo_popup: Option<InitRepoConfirmPopup>,
    restart_research_popup: Option<RestartResearchConfirmPopup>,
    /// `x` on a workspace's repo row: take that repository off the board.
    repo_remove_popup: Option<RepoRemovePopup>,
    /// `a` on a workspace's sidebar rows: put a child repository on the board.
    repo_add_popup: Option<RepoAddPopup>,
    // Channel for receiving background worktree setup results
    setup_rx: Option<mpsc::Receiver<SetupResult>>,
    // Phase detection
    phase_status_cache: HashMap<String, (PhaseStatus, Instant)>,
    /// Paces the MCP transition-queue read, which is a SQLite query.
    last_transition_poll: Instant,
    /// Raised by the control connection when tmux reports a window closing.
    window_events: Arc<AtomicBool>,
    // Idle detection: (content_hash, last_change_time) per task
    pane_content_hashes: HashMap<String, (u64, Instant)>,
    /// Why a task is Blocked, as reported by its agent's hook payload.
    blocked_reasons: HashMap<String, String>,
    /// Tasks whose agent is parked on a trust / permission prompt agtx declined to
    /// answer. Kept apart from `blocked_reasons` because the orchestrator must
    /// treat these differently: a nudge would be typed straight into the dialog.
    trust_blocked: HashSet<String>,
    // Guard: task IDs for which merge-conflict check has already been performed
    merge_conflict_checked: HashSet<String>,
    // Guard: task IDs for which stuck-task notification has been fired (reset on phase advance)
    stuck_task_notified: HashSet<String>,
    // When each task first became Idle (for stuck-task detection)
    stuck_task_idle_since: HashMap<String, Instant>,
    cached_plugin: Option<Option<WorkflowPlugin>>,
    // Transient warning message shown in footer (auto-clears after a few seconds)
    warning_message: Option<(String, Instant)>,
    // Plugin selection popup
    plugin_select_popup: Option<PluginSelectPopup>,
    // Orchestrator agent tmux target (e.g. "project:orchestrator")
    orchestrator_session: Option<String>,
    // Set to true once the orchestrator agent is ready and has received the skill command.
    // Gates notification delivery so we don't send into a pane that's still initializing.
    orchestrator_ready: Arc<AtomicBool>,
    // Orchestrator idle detection for push notifications
    orchestrator_last_content: String,
    orchestrator_stable_since: Option<Instant>,
    orchestrator_last_check: Instant,
    // Background session refresh channel (non-blocking phase status polling)
    session_refresh_rx: Option<mpsc::Receiver<SessionRefreshResult>>,
    // Release check: spawned once at startup, consumed non-blocking like the
    // session refresh above. `None` in the receiver means "no newer release" —
    // every failure (offline, no curl, rate limit) arrives that way too, so a
    // missing notice is the only symptom a broken check can have.
    update_rx: Option<mpsc::Receiver<Option<crate::update::UpdateInfo>>>,
    update_available: Option<crate::update::UpdateInfo>,
    // Update popup ([u]) and the background install it can start
    update_popup: Option<UpdatePopup>,
    update_install_rx: Option<mpsc::Receiver<Result<String, String>>>,
    // Cache of dependency satisfaction per task ID (refreshed with tasks)
    deps_satisfied_cache: HashMap<String, bool>,
    /// Each card's dependency markers ("waits on" / "blocks"), computed from
    /// the whole board in `refresh_tasks`.
    dep_counts: HashMap<String, crate::tui::dep_graph::DepCounts>,
    // Full-screen dependency-graph overlay (Shift+D)
    dep_graph_popup: Option<DepGraphPopup>,
    /// The `W` overlay: serve the board to a phone, and manage paired devices.
    mobile_popup: Option<crate::tui::serve_control::MobilePopup>,
    /// The `F` overlay: fetch the board's repos and fast-forward their base
    /// branches. Kept while hidden so a run closed mid-way still completes.
    sync_popup: Option<crate::tui::sync::SyncPopup>,
    /// The child `agtx serve`, if one is running.
    ///
    /// Held here and **not on the popup**, because the popup is a view that is
    /// dropped whenever the overlay closes — and dropping a `ServeSession`
    /// kills the child. Someone opens `W`, scans, closes it, and carries on
    /// using the board; the server has to survive that.
    serve_session: Option<crate::tui::serve_control::ServeSession>,
    // Tasks awaiting serialized worktree setup, with what each was asked to do.
    // Worktree setup runs one-at-a-time via `setup_rx`; this queue is drained as
    // each setup completes. Fed by the dependency view's batch move and by MCP
    // transition requests, which is why the intent travels with the id: those
    // two disagree about where a Backlog task should land.
    setup_queue: VecDeque<QueuedSetup>,
    instance_id: String,
    /// The workspace this board is, when it is one: the repositories its tasks
    /// run in. `None` for a single-repo project. See `crate::workspace`.
    workspace: Option<crate::workspace::Workspace>,
    /// The repository the sidebar narrowed the board to (a `RepoEntry::rel`).
    /// Only meaningful with `workspace`.
    repo_filter: Option<String>,
}

/// Where a queued Backlog task should go once a setup slot frees up.
///
/// The dependency overlay and the MCP queue want different things from the same
/// mechanism: the overlay moves whatever the user marked and lets each task's
/// plugin decide between research and planning, while an MCP request names one
/// transition and must not be answered with a different one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupIntent {
    /// Research if the task's plugin defines a research command, else planning.
    PluginDefault,
    Research,
    /// Research on a task that already has a session: close it and start a
    /// fresh one in the same worktree. Its own intent, so the dependency
    /// overlay's `PluginDefault` never restarts a running session.
    RestartResearch,
    Planning,
    Running,
}

/// A task waiting for the single worktree-setup slot.
#[derive(Debug, Clone)]
struct QueuedSetup {
    task_id: String,
    intent: SetupIntent,
    /// The MCP transition request this came from, if any. It stays claimed and
    /// unprocessed — so `get_transition_status` reports `pending` — until the
    /// drain either starts the setup or gives up on it. Marking it completed at
    /// enqueue time would tell a caller the task had moved while it was still
    /// sitting in a queue.
    request_id: Option<String>,
}

/// What `execute_transition_request` did with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransitionOutcome {
    /// Handled now; the caller marks it processed.
    Applied,
    /// Waiting for the setup slot. The drain owns marking it from here.
    Queued,
}

/// State for the dependency-graph overlay.
struct DepGraphPopup {
    graph: crate::tui::dep_graph::DepGraph,
    /// Cursor index into `graph.nodes`.
    selected: usize,
    /// Task IDs marked for batch-move (only unblocked nodes are markable).
    marked: HashSet<String>,
    /// Horizontal scroll offset, in levels (columns), for wide graphs. Owned and
    /// corrected by the draw pass each frame so the selected node stays on
    /// screen; the key handler only moves `selected` and lets render re-clamp.
    scroll_levels: Cell<usize>,
    /// Number of level-columns that fit on screen, recorded by the last draw.
    /// Used only for the footer hint. Starts at 1, corrected on first render.
    visible_levels: Cell<usize>,
}

/// State for confirming move to Done
#[derive(Debug, Clone)]
struct DoneConfirmPopup {
    task_id: String,
    pr_number: i32,
    pr_state: DoneConfirmPrState,
}

#[derive(Debug, Clone)]
enum DoneConfirmPrState {
    Open,
    Merged,
    Closed,
    UncommittedChanges,
    Unknown,
}

/// State for confirming move when phase is incomplete (agent still working)
#[derive(Debug, Clone)]
struct MoveConfirmPopup {
    task_id: String,
    from_status: TaskStatus,
    to_status: TaskStatus,
}

/// Result from background worktree setup (research, planning, move-to-running)
struct SetupResult {
    task_id: String,
    session_name: String,
    worktree_path: String,
    branch_name: String,
    new_status: Option<TaskStatus>,
    agent: String,
    plugin: Option<String>,
    /// The profile the window was created under, stamped onto a task that had
    /// none so a later resume finds the same session store.
    profile: Option<String>,
    warning: Option<String>,
    error: Option<String>,
}

/// The prompt that follows `/agtx:split`: the epic, and the children it already
/// has, so a re-run proposes only what is missing. On a workspace board it also
/// names each child's repository and every repository a new child may target.
fn split_prompt(epic: &Task, children: &[Task], repos: &[crate::workspace::RepoEntry]) -> String {
    let mut out = format!(
        "Split the epic \"{}\" (id {}) into child tasks.\n",
        epic.title, epic.id
    );
    if children.is_empty() {
        out.push_str("It has no children yet.\n");
    } else {
        out.push_str("Existing children — add only what is missing:\n");
        for child in children {
            let repo = child
                .repo_path
                .as_deref()
                .map(|r| format!(" — repo `{r}`"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- [{}] {} ({}){}\n",
                child.status.as_str(),
                child.title,
                child.id,
                repo
            ));
        }
    }
    if !repos.is_empty() {
        let names: Vec<String> = repos.iter().map(|r| format!("`{}`", r.rel)).collect();
        out.push_str(&format!(
            "This board is a workspace. Every child names one of its repositories: {}.\n",
            names.join(", ")
        ));
        match epic.repo_path.as_deref() {
            Some(r) => out.push_str(&format!(
                "A child with no repo goes to the epic's own, `{r}`.\n"
            )),
            None => out.push_str("The epic spans the workspace: every child must name its repo.\n"),
        }
    }
    agent::spec::normalize_prompt(&out)
}

/// The card / notification text for a task parked on a security prompt.
///
/// Names the agent and the action, because the fix is not something agtx can do:
/// the user answers in the agent's own pane, or trusts the project once and every
/// later worktree inherits it.
fn trust_blocked_reason(agent: &str, dialog: &str) -> String {
    format!(
        "{agent} is waiting on a trust prompt (\"{dialog}\") — answer it in the pane, \
         or run {agent} once in the project root and confirm there"
    )
}

/// Per-task result from the background session refresh thread.
struct SessionTaskStatus {
    task_id: String,
    phase_status: PhaseStatus,
    /// Content hash from tmux capture (for idle detection on main thread).
    content_hash: Option<u64>,
    /// Task status (needed for merge-conflict check on main thread).
    status: TaskStatus,
    /// Worktree path (needed for merge-conflict check).
    worktree_path: Option<String>,
    /// Tmux session name (needed for merge-conflict check).
    session_name: Option<String>,
    /// Agent name (needed for merge-conflict skill dispatch).
    agent: String,
    /// Whether this task was already Ready before this refresh cycle.
    was_ready: bool,
    /// The agent's own report of its state, when it writes one.
    hook_status: Option<hook_status::AgentHookStatus>,
    /// Set when the pane is showing a trust / permission prompt that agtx is
    /// deliberately not answering (`auto_trust = false`). The task is waiting on a
    /// person, not on the agent, so it reads as `Blocked` rather than `Working`.
    awaiting_trust: Option<String>,
}

/// Results sent back from the background session refresh thread.
struct SessionRefreshResult {
    statuses: Vec<SessionTaskStatus>,
}

/// A dictation into one wizard field.
struct VoiceSession {
    /// The step it was started on. The transcript goes into that field, and
    /// only while the wizard is still on it.
    field: WizardStep,
    /// Started by holding Space, so it ends when the repeats stop — rather
    /// than by `C-r`, which ends only on a second `C-r`.
    held: bool,
    phase: VoicePhase,
}

enum VoicePhase {
    /// The microphone is open. Every key but `Esc` and `C-r` is swallowed:
    /// the transcript lands at the caret, and the caret must stay put.
    Recording(Box<dyn crate::voice::ActiveRecording>),
    /// The recorder stopped; a thread is turning the audio into text.
    Transcribing(mpsc::Receiver<Result<String>>),
}

/// What a PR thread (create, or push to an existing PR) reports back. The
/// thread does git and provider work only; the main thread records the
/// outcome and moves the task to Review (`finish_pr_result`).
#[derive(Debug)]
struct PrResult {
    task_id: String,
    outcome: Result<PrOutcome, String>,
}

#[derive(Debug)]
struct PrOutcome {
    /// `Some` for a newly created PR, `None` for a push to an existing one.
    pr_number: Option<i32>,
    pr_url: String,
}

/// State for PR creation status popup (loading/success/error)
#[derive(Debug, Clone)]
struct PrStatusPopup {
    status: PrCreationStatus,
    pr_url: Option<String>,
    error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum PrCreationStatus {
    Creating,
    Pushing, // Pushing to existing PR
    Success,
    Error,
}

/// What a `DiffPopup` shows: it sets the title and how lines are coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextPopupKind {
    /// A task's diff (`d`).
    Diff,
    /// A repository's recent commits (`L` on a project list).
    History,
}

/// A read-only, scrollable text popup: a task's diff or a repo's history.
#[derive(Debug, Clone)]
struct DiffPopup {
    kind: TextPopupKind,
    title: String,
    diff_content: String,
    scroll_offset: usize,
}

/// State for task search popup
#[derive(Debug, Clone)]
struct TaskSearchState {
    query: String,
    matches: Vec<TaskMatch>,
    selected: usize,
}

/// Which part of a task a search query matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskMatchVia {
    Title,
    Description,
    Id,
}

/// One task search result.
#[derive(Debug, Clone)]
struct TaskMatch {
    id: String,
    title: String,
    status: TaskStatus,
    via: TaskMatchVia,
}

/// State for PR creation confirmation popup
#[derive(Debug, Clone)]
struct PrConfirmPopup {
    task_id: String,
    pr_title: String,
    pr_body: String,
    editing_title: bool, // true = editing title, false = editing body
    generating: bool,    // true while agent is generating description
    /// The agent generating the description, named by the spinner.
    agent: String,
    /// First visible line of the description. `None` follows the end, where
    /// the caret is (editing only appends and pops).
    body_scroll: Option<u16>,
    /// `(max_scroll, visible lines)` of the description as last drawn, written
    /// by the renderer so paging knows how far it can go.
    body_view: Cell<(u16, u16)>,
}

impl PrConfirmPopup {
    /// The first visible description line, resolving "follow the end".
    fn body_top(&self) -> u16 {
        let (max_scroll, _) = self.body_view.get();
        self.body_scroll.unwrap_or(max_scroll).min(max_scroll)
    }

    fn body_page(&self) -> u16 {
        self.body_view.get().1.max(1)
    }

    fn scroll_body_up(&mut self) {
        self.body_scroll = Some(self.body_top().saturating_sub(self.body_page()));
    }

    /// Paging past the last page returns to following the end.
    fn scroll_body_down(&mut self) {
        let (max_scroll, _) = self.body_view.get();
        let next = self.body_top().saturating_add(self.body_page());
        self.body_scroll = (next < max_scroll).then_some(next);
    }
}

/// Info about a project for the sidebar
#[derive(Debug, Clone)]
struct ProjectInfo {
    name: String,
    path: String,
    kind: ProjectKind,
}

/// What a sidebar row opens. A workspace is listed with its repositories
/// beneath it; those rows are not in `index.db` — they open their workspace
/// narrowed to one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProjectKind {
    Project,
    Workspace,
    /// A repository of the workspace at `path`, by `RepoEntry::rel`.
    Repo(String),
}

impl ProjectInfo {
    /// The sidebar text: repositories indented under their workspace.
    fn row_label(&self) -> String {
        match self.kind {
            ProjectKind::Project => self.name.clone(),
            ProjectKind::Workspace => format!("{} \u{25c7}", self.name),
            ProjectKind::Repo(_) => format!("  \u{2514} {}", self.name),
        }
    }

    /// The repository filter opening this row sets.
    fn repo_filter(&self) -> Option<String> {
        match &self.kind {
            ProjectKind::Repo(rel) => Some(rel.clone()),
            _ => None,
        }
    }
}

/// State for file search dropdown
#[derive(Debug, Clone)]
struct FileSearchState {
    pattern: String,
    matches: Vec<String>,
    selected: usize,
    start_pos: usize, // Position in the input buffer where trigger was typed
}

/// A discovered skill command from an agent's native directory
#[derive(Debug, Clone)]
struct SkillEntry {
    command: String,     // agent-native: "/agtx:plan" or "$agtx-plan"
    description: String, // from frontmatter or file stem
}

/// State for skill search dropdown (triggered by `/`)
#[derive(Debug, Clone)]
struct SkillSearchState {
    pattern: String,
    matches: Vec<SkillEntry>,
    all_skills: Vec<SkillEntry>, // cached full list for re-filtering
    selected: usize,
    start_pos: usize, // cursor position where `/` was typed
}

/// State for task reference search dropdown (triggered by `!`)
#[derive(Debug, Clone)]
struct TaskRefSearchState {
    pattern: String,
    matches: Vec<(String, String, TaskStatus)>, // (id, title, status)
    selected: usize,
    start_pos: usize, // cursor position where `!` was typed
}

/// The list behaviour shared by the three prompt dropdowns.
///
/// All of them are a match list with a cursor, and all of them are driven by
/// the same four keys — the only thing that differs is what a match *is*.
trait SearchList {
    fn match_count(&self) -> usize;
    fn selected_index(&mut self) -> &mut usize;

    fn select_prev(&mut self) {
        let selected = self.selected_index();
        *selected = selected.saturating_sub(1);
    }

    fn select_next(&mut self) {
        let last = self.match_count().saturating_sub(1);
        let selected = self.selected_index();
        if *selected < last {
            *selected += 1;
        }
    }
}

impl SearchList for FileSearchState {
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&mut self) -> &mut usize {
        &mut self.selected
    }
}

impl SearchList for SkillSearchState {
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&mut self) -> &mut usize {
        &mut self.selected
    }
}

impl SearchList for TaskRefSearchState {
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&mut self) -> &mut usize {
        &mut self.selected
    }
}

/// State for delete confirmation popup
#[derive(Debug, Clone)]
struct DeleteConfirmPopup {
    task_id: String,
    task_title: String,
    /// Children kept when the task is an epic; the confirmation says so.
    child_count: usize,
}

/// State for the archive confirmation: `x` on a Done card, or `X` in Done.
#[derive(Debug, Clone)]
struct ArchiveConfirmPopup {
    /// Every row the archive takes, an epic's children included.
    ids: Vec<String>,
    /// What the popup names: the task's title, or "N Done tasks".
    label: String,
}

/// Confirmation before joining a repository's own board into its workspace.
/// Holds only what was checked when it opened; the join re-checks everything.
#[derive(Debug, Clone)]
struct JoinConfirmPopup {
    workspace_root: PathBuf,
    repo_root: PathBuf,
    task_count: usize,
}

/// Confirmation before running `git init` in a directory the user wants as a
/// project: agtx may have been started there by accident.
#[derive(Debug, Clone)]
struct InitRepoConfirmPopup {
    path: PathBuf,
}

/// Confirmation before restarting research on a Backlog task that already has
/// a session: the restart closes the running agent.
#[derive(Debug, Clone)]
struct RestartResearchConfirmPopup {
    task_id: String,
    task_title: String,
}

/// A bordered, centred popup sized to its lines, clamped to `area`.
fn draw_text_popup(frame: &mut Frame, area: Rect, title: &'static str, lines: Vec<Line<'static>>) {
    let widest = lines.iter().map(|l| l.width()).max().unwrap_or(60);
    let width = (widest as u16 + 6).min(area.width.saturating_sub(4));
    let height = (lines.len() as u16 + 4).min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup_area);
    frame.render_widget(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow)),
        popup_area,
    );
    let inner = popup_area.inner(ratatui::layout::Margin {
        horizontal: 2,
        vertical: 1,
    });
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(Color::White))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

/// The `[u]` popup: the versions, and the install's progress. Drawn on the board
/// and on the dashboard.
fn draw_update_popup(state: &AppState, popup: &UpdatePopup, frame: &mut Frame, area: Rect) {
    let popup_area = centered_rect(60, 30, area);
    frame.render_widget(Clear, popup_area);

    let main_block = Block::default()
        .title(" Update Available ")
        .borders(Borders::ALL)
        .border_style(
            Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)),
        );
    frame.render_widget(main_block, popup_area);

    let inner = popup_area.inner(ratatui::layout::Margin {
        horizontal: 2,
        vertical: 1,
    });

    let selected = hex_to_color(&state.config.theme.color_selected);
    let dimmed = hex_to_color(&state.config.theme.color_dimmed);
    let mut lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  current ", Style::default().fg(dimmed)),
            Span::styled(popup.info.current.to_string(), Style::default()),
            Span::styled("  →  latest ", Style::default().fg(dimmed)),
            Span::styled(
                popup.info.latest.to_string(),
                Style::default().fg(selected).add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    if !popup.info.html_url.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("  {}", popup.info.html_url),
            Style::default().fg(dimmed),
        )));
    }
    lines.push(Line::from(""));
    match (&popup.status, popup.installing) {
        (Some(status), _) => lines.push(Line::from(Span::styled(
            format!("  {}", status),
            Style::default().fg(selected),
        ))),
        (None, true) => lines.push(Line::from(Span::styled(
            "  installing…",
            Style::default().fg(selected),
        ))),
        (None, false) => lines.push(Line::from(Span::styled(
            "  [Enter] install    [Esc] close",
            Style::default().fg(dimmed),
        ))),
    }
    let content = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(content, inner);
}

/// A footer message followed by whatever else the user should hear.
fn with_notes(message: String, notes: &[String]) -> String {
    notes.iter().fold(message, |acc, n| format!("{acc} — {n}"))
}

/// Confirmation before taking a repository off a workspace's board. Holds
/// only what was checked when it opened; the removal re-checks.
#[derive(Debug, Clone)]
struct RepoRemovePopup {
    workspace_root: PathBuf,
    rel: String,
    /// Done tasks in the repository: kept in the database, shown in the text.
    done_count: usize,
    /// `repos` is unset, so the removal writes the discovered list.
    materialises: bool,
}

/// Picker of a workspace's child repositories that its `repos` list leaves out.
#[derive(Debug, Clone)]
struct RepoAddPopup {
    workspace_root: PathBuf,
    /// Child repositories off the board: what can be picked.
    repos: Vec<String>,
    /// Child folders that are not git repositories: shown, not addable.
    other_dirs: Vec<String>,
    /// `repos` is unset, so discovery already lists every child repository.
    auto_discovery: bool,
    selected: usize,
}

/// How many non-repository folders the add picker names before summarising.
const REPO_ADD_OTHER_DIRS_SHOWN: usize = 8;

/// State for trust-on-first-use confirmation popup
#[derive(Debug, Clone)]
struct TrustConfirmPopup {
    project_path: std::path::PathBuf,
    /// The suppressed fields, verbatim.
    ///
    /// `App::new` strips these before anything can run them, so the popup
    /// re-reads the file to show them: consenting to a script you cannot see is
    /// not consent. Each entry is (field name, value).
    dangerous: Vec<(&'static str, String)>,
}

/// State for asking if user wants to create PR when moving to Review
#[derive(Debug, Clone)]
struct ReviewConfirmPopup {
    task_id: String,
    task_title: String,
    /// The base the branch has no commits ahead of, when the worktree holds
    /// nothing a PR could carry. Then only "move without a PR" is offered.
    nothing_to_pr: Option<String>,
}

/// State for plugin selection popup
#[derive(Debug, Clone)]
struct PluginSelectPopup {
    selected: usize,
    options: Vec<PickOption>,
}

/// The `[u]` popup: what is available, and one key to install it.
#[derive(Debug, Clone)]
struct UpdatePopup {
    info: crate::update::UpdateInfo,
    /// The last line `install_release` reported, or the final outcome. The
    /// install runs on a background thread; this is the only thing the draw
    /// path reads.
    status: Option<String>,
    installing: bool,
}

impl AppState {
    /// Which wizard step is open, if any. The one place anything outside the
    /// wizard asks about input mode.
    fn wizard_step(&self) -> Option<WizardStep> {
        self.wizard.as_ref().map(|w| w.step())
    }
}

/// A phase status as the board words it: a task card's footer and an epic's
/// lane header use the same label.
fn phase_label(status: PhaseStatus) -> &'static str {
    match status {
        PhaseStatus::Ready => "✓ Ready",
        PhaseStatus::Working => "● Working",
        PhaseStatus::Blocked => "? Blocked",
        PhaseStatus::Idle => "Ⅱ Idle",
        PhaseStatus::Exited => "× Exited",
    }
}

/// Whether a card draws a phase indicator: tasks with a phase in flight, and a
/// Backlog task with a research session. The board's per-status counts read
/// the same rule, so they count exactly the glyphs the cards show.
fn shows_phase_indicator(task: &Task) -> bool {
    matches!(
        task.status,
        TaskStatus::Planning | TaskStatus::Running | TaskStatus::Review
    ) || (task.status == TaskStatus::Backlog && task.session_name.is_some())
}

/// The glyph and style a card draws for a phase status (no trailing space).
/// Shared by the card and the per-status counts beside the column headers.
fn phase_glyph(status: PhaseStatus, theme: &ThemeConfig) -> (&'static str, Style) {
    match status {
        PhaseStatus::Ready => ("\u{2713}", Style::default().fg(Color::Green)),
        // Static, not a spinner. An animated frame is a redraw of the whole
        // board, and on an otherwise idle board it would be the *only* thing
        // forcing one — ten a second, forever, to rotate a glyph. The card
        // already says a task is running; motion adds nothing the icon does not.
        PhaseStatus::Working => ("\u{25b6}", Style::default().fg(Color::Yellow)),
        PhaseStatus::Blocked => (
            "?",
            Style::default()
                .fg(hex_to_color(&theme.color_accent))
                .bold(),
        ),
        PhaseStatus::Idle => (
            "\u{23f8}",
            Style::default().fg(hex_to_color(&theme.color_dimmed)),
        ),
        PhaseStatus::Exited => ("\u{2717}", Style::default().fg(Color::Red)),
    }
}

/// How many cards show each phase status. A card counts only when it draws an
/// indicator (`shows_phase_indicator`) and has a polled status — a card with
/// no glyph is covered by the column's plain card count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PhaseCounts {
    blocked: usize,
    ready: usize,
    idle: usize,
    working: usize,
    exited: usize,
}

impl PhaseCounts {
    fn tally<'a>(
        tasks: impl IntoIterator<Item = &'a Task>,
        cache: &HashMap<String, (PhaseStatus, Instant)>,
    ) -> Self {
        let mut counts = Self::default();
        for task in tasks {
            if !shows_phase_indicator(task) {
                continue;
            }
            if let Some((status, _)) = cache.get(&task.id) {
                counts.add(*status);
            }
        }
        counts
    }

    fn add(&mut self, status: PhaseStatus) {
        match status {
            PhaseStatus::Blocked => self.blocked += 1,
            PhaseStatus::Ready => self.ready += 1,
            PhaseStatus::Idle => self.idle += 1,
            PhaseStatus::Working => self.working += 1,
            PhaseStatus::Exited => self.exited += 1,
        }
    }

    /// Non-zero counts, attention first: Blocked, Ready, Idle, Working, Exited.
    fn entries(&self) -> Vec<(PhaseStatus, usize)> {
        [
            (PhaseStatus::Blocked, self.blocked),
            (PhaseStatus::Ready, self.ready),
            (PhaseStatus::Idle, self.idle),
            (PhaseStatus::Working, self.working),
            (PhaseStatus::Exited, self.exited),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .collect()
    }
}

impl std::ops::AddAssign for PhaseCounts {
    fn add_assign(&mut self, other: Self) {
        self.blocked += other.blocked;
        self.ready += other.ready;
        self.idle += other.idle;
        self.working += other.working;
        self.exited += other.exited;
    }
}

/// `?1 ✓2 ▶3`: each non-zero count as glyph + number in the card glyph's
/// style, one space apart. Empty when nothing has a status.
fn phase_count_spans(counts: &PhaseCounts, theme: &ThemeConfig) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (i, (status, n)) in counts.entries().into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let (glyph, style) = phase_glyph(status, theme);
        spans.push(Span::styled(format!("{glyph}{n}"), style));
    }
    spans
}

/// Width of spans in characters, the measure the board's headers pad by.
fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

pub struct App {
    terminal: Terminal,
    state: AppState,
}

impl App {
    pub fn new(mode: AppMode, flags: crate::FeatureFlags) -> Result<Self> {
        Self::with_ops(
            mode,
            flags,
            Arc::new(RealTmuxOps),
            Arc::new(RealGitOps),
            Arc::new(RealGitHubOps),
            Arc::new(agent::RealAgentRegistry::new("claude")),
        )
    }

    pub fn with_ops(
        mode: AppMode,
        flags: crate::FeatureFlags,
        tmux_ops: Arc<dyn TmuxOperations>,
        git_ops: Arc<dyn GitOperations>,
        git_provider_ops: Arc<dyn GitProviderOperations>,
        agent_registry: Arc<dyn agent::AgentRegistry>,
    ) -> Result<Self> {
        // Setup terminal
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        // No Kitty-keyboard-protocol push here, deliberately. It was added so
        // `Shift+Enter` could be told apart from `Enter` — both are a bare CR
        // otherwise — but `supports_keyboard_enhancement()` **blocks for up to
        // two seconds** on any terminal that does not answer the query, which
        // is a real cost on every launch for a chord that then still did not
        // arrive through tmux. `\`+Enter and `C-j` need no negotiation.
        let backend = CrosstermBackend::new(stdout);
        let terminal = ratatui::Terminal::new(AppBackend::Crossterm(backend))?;

        // Load configs
        let global_config = GlobalConfig::load().unwrap_or_default();
        let global_db = Database::open_global()?;

        // Detect available agents
        let available_agents = agent::detect_available_agents();

        // A repository joined into a workspace opens as that workspace,
        // narrowed to the repository: its own board is a pre-join copy.
        let (mode, joined) = match mode {
            AppMode::Project(path) => {
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                match crate::join::joined_redirect(&global_db, &canonical) {
                    Some((workspace, rel)) => (
                        AppMode::Project(workspace.clone()),
                        Some((canonical, workspace, rel)),
                    ),
                    None => (AppMode::Project(path), None),
                }
            }
            mode => (mode, None),
        };

        // Setup based on mode
        let (db, project_path, project_name, tmux_project_name, project_config, trust_warning) =
            match &mode {
                AppMode::Dashboard => (
                    None,
                    None,
                    "Dashboard".to_string(),
                    tmux::safe_session_name("Dashboard"),
                    ProjectConfig::default(),
                    None,
                ),
                AppMode::Project(path) => {
                    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                    let name = crate::join::board_name(&canonical);
                    let tmux_name = tmux::safe_session_name(&name);
                    let mut project_config = ProjectConfig::load(&canonical).unwrap_or_default();
                    let db = Database::open_project(&canonical)?;

                    // Trust-on-first-use: suppress dangerous config fields from untrusted projects
                    let trust_store = crate::config::TrustStore::load().unwrap_or_default();
                    let trust_warning = if !trust_store.is_trusted(&canonical) {
                        if project_config.init_script.is_some()
                            || project_config.copy_files.is_some()
                            || project_config.cleanup_script.is_some()
                        {
                            tracing::warn!(
                                project = %canonical.display(),
                                "Untrusted project config — init_script, cleanup_script, and copy_files suppressed"
                            );
                            project_config.init_script = None;
                            project_config.cleanup_script = None;
                            project_config.copy_files = None;
                            Some("Untrusted project config: init_script, cleanup_script, and copy_files disabled. Run `agtx trust` to enable.".to_string())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    // Register project in global database
                    let project = crate::db::Project::new(&name, canonical.to_string_lossy());
                    global_db.upsert_project(&project)?;

                    // Ensure tmux session exists for this project
                    ensure_project_tmux_session(&tmux_name, &canonical, tmux_ops.as_ref());

                    (
                        Some(db),
                        Some(canonical),
                        name,
                        tmux_name,
                        project_config,
                        trust_warning,
                    )
                }
            };

        let config = MergedConfig::merge(&global_config, &project_config);

        // One broker for the process. Popup keys are enqueued onto it, so the
        // input thread never waits for a tmux subprocess. Whether the broker
        // then writes through a control connection or one process per key is a
        // runtime decision it makes for itself: this only says not to try the
        // control connection at all.
        let mut input_config = InputConfig::new(tmux::agent_server(), &tmux_project_name);
        input_config.control_mode = control_mode_enabled();
        // tmux reports a window closing on this same connection, even with
        // `no-output`. That is how an exited agent becomes an `Exited` card
        // promptly instead of on the status refresh's next tick.
        let window_events = Arc::new(AtomicBool::new(false));
        input_config.window_events = Some(Arc::clone(&window_events));
        let input_sink = tmux::input::spawn(input_config, Arc::clone(&tmux_ops));

        // If the project is untrusted, also suppress plugin init_scripts
        // by forcing no_init_scripts in the flags
        let mut flags = flags;
        if trust_warning.is_some() {
            flags.no_init_scripts = true;
        }

        let mut app = Self {
            terminal,
            state: AppState {
                mode,
                flags,
                should_quit: false,
                board: BoardState::new(),
                wizard: None,
                config_editor: None,
                help_scroll: None,
                help_max_scroll: Cell::new(0),
                board_page_rows: Cell::new(4),
                project_list_offset: Cell::new(0),
                plugins_filtered_for: None,
                db,
                global_db,
                config,
                project_path,
                project_name: project_name.clone(),
                tmux_project_name: tmux_project_name.clone(),
                available_agents,
                tmux_ops,
                input_sink,
                git_ops,
                git_provider_ops,
                agent_registry,
                sidebar_visible: true,
                sidebar_focused: false,
                projects: vec![],
                selected_project: 0,
                sidebar_all: Vec::new(),
                sidebar_folds: HashMap::new(),
                sidebar_anchor: None,
                show_project_list: false,
                shell_popup: None,
                file_search: None,
                skill_search: None,
                task_ref_search: None,
                task_search: None,
                pr_confirm_popup: None,
                diff_popup: None,
                file_browser: None,
                pr_generation_rx: None,
                voice_engine: Arc::new(crate::voice::SystemVoice),
                voice_hold: crate::voice::hold::HoldDetector::new(),
                voice: None,
                pr_status_popup: None,
                pr_creation_rx: None,
                setup_rx: None,
                done_confirm_popup: None,
                move_confirm_popup: None,
                skip_move_confirm: false,
                delete_confirm_popup: None,
                archive_confirm_popup: None,
                review_confirm_popup: None,
                trust_confirm_popup: None,
                join_confirm_popup: None,
                init_repo_popup: None,
                restart_research_popup: None,
                repo_remove_popup: None,
                repo_add_popup: None,
                phase_status_cache: HashMap::new(),
                last_transition_poll: Instant::now(),
                window_events,
                pane_content_hashes: HashMap::new(),
                blocked_reasons: HashMap::new(),
                trust_blocked: HashSet::new(),
                merge_conflict_checked: HashSet::new(),
                stuck_task_notified: HashSet::new(),
                stuck_task_idle_since: HashMap::new(),
                cached_plugin: None,
                warning_message: None,
                plugin_select_popup: None,
                orchestrator_session: None,
                orchestrator_ready: Arc::new(AtomicBool::new(false)),
                orchestrator_last_content: String::new(),
                orchestrator_stable_since: None,
                orchestrator_last_check: Instant::now(),
                session_refresh_rx: None,
                update_rx: None,
                update_available: None,
                update_popup: None,
                update_install_rx: None,
                deps_satisfied_cache: HashMap::new(),
                dep_counts: HashMap::new(),
                dep_graph_popup: None,
                mobile_popup: None,
                sync_popup: None,
                serve_session: None,
                setup_queue: VecDeque::new(),
                instance_id: uuid::Uuid::new_v4().to_string(),
                workspace: None,
                repo_filter: joined.as_ref().map(|(_, _, rel)| rel.clone()),
            },
        };
        app.reload_workspace();

        // Load and cache workflow plugin
        app.state.cached_plugin = Some(load_plugin_if_configured(
            &app.state.config,
            app.state.project_path.as_deref(),
        ));

        // Load tasks if in project mode
        app.refresh_tasks()?;
        app.state.board.focus_first_lane();
        // Load projects from global database
        app.refresh_projects()?;

        // Re-deploy agent configs for worktrees set up by a different agtx
        // binary or for a different board.
        app.redeploy_stale_worktree_configs();

        // A profile name that resolves to nothing would launch under the
        // agent's default account; say so rather than let it happen silently.
        if app.state.warning_message.is_none() {
            let repo_defaults: Vec<String> = app
                .state
                .workspace
                .as_ref()
                .map(|ws| {
                    ws.repos
                        .iter()
                        .filter_map(|r| {
                            crate::workspace::RepoSettings::load(
                                &app.board_root(),
                                Some(&r.rel),
                                &app.state.config,
                                app.state.flags.no_init_scripts,
                            )
                            .default_profile
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(warning) = undefined_profile_warning(
                &app.state.config,
                &repo_defaults,
                &app.state.board.tasks,
            ) {
                app.state.warning_message = Some((warning, Instant::now()));
            }
        }

        // Recover tasks whose tmux windows were lost (server restart, manual kill, etc.)
        {
            let tasks_to_recover: Vec<_> = app
                .state
                .board
                .tasks
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        TaskStatus::Planning | TaskStatus::Running | TaskStatus::Review
                    ) && t.session_name.is_some()
                        && t.worktree_path.is_some()
                })
                .filter(|t| {
                    let sn = t.session_name.as_ref().unwrap();
                    !app.state.tmux_ops.window_exists(sn).unwrap_or(true)
                })
                .cloned()
                .collect();

            for task in &tasks_to_recover {
                let agent_ops = app.state.agent_registry.get(&task.agent);
                let _ = recover_task_session(
                    task,
                    &app.state.tmux_project_name,
                    app.state.project_path.as_deref().unwrap_or(Path::new(".")),
                    app.state.tmux_ops.as_ref(),
                    agent_ops.as_ref(),
                    &app.task_profile_env(task),
                );
            }
        }

        if let Some(orch_target) = detect_existing_orchestrator(
            app.state.flags.experimental,
            app.state.tmux_ops.as_ref(),
            &app.state.tmux_project_name,
            app.state.db.as_ref(),
            &app.state.board.tasks,
            app.state.project_path.as_deref(),
        ) {
            app.state.orchestrator_session = Some(orch_target.clone());
            let tmux_ops = Arc::clone(&app.state.tmux_ops);
            let ready_flag = Arc::clone(&app.state.orchestrator_ready);
            let auto_trust = app.state.config.auto_trust;
            // The orchestrator runs the project's default agent, not claude —
            // pass its name so readiness detection uses its real indicators.
            let agent_name = app.state.config.default_agent.clone();
            std::thread::spawn(move || {
                if wait_for_agent_ready(
                    &tmux_ops,
                    &orch_target,
                    Some(agent_name.as_str()),
                    auto_trust,
                )
                .is_some()
                {
                    ready_flag.store(true, Ordering::Release);
                }
            });
        }

        // Release check, on a background thread so a slow or hung network never
        // delays the first frame. Deliberately not in `new_for_test`: the test
        // suite must not make network calls.
        if crate::update::check::checks_enabled(app.state.config.update_check) {
            let (tx, rx) = mpsc::channel();
            app.state.update_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(crate::update::check_for_update().unwrap_or(None));
            });
        }

        app.open_first_run_editor();

        if let Some(warning) = app.workspace_startup_warning() {
            app.state.warning_message = Some((warning, Instant::now()));
        }
        if let Some((repo, workspace, _)) = &joined {
            app.state.warning_message = Some((
                format!(
                    "{} was joined into {} — showing the workspace",
                    repo.display(),
                    workspace.display()
                ),
                Instant::now(),
            ));
        }

        // Display trust confirmation popup if project config was suppressed
        if trust_warning.is_some() {
            if let Some(ref path) = app.state.project_path {
                // Re-read from disk: the merged config has already had these
                // stripped, which is the whole reason the popup exists.
                let on_disk = ProjectConfig::load(path).unwrap_or_default();
                app.state.trust_confirm_popup = Some(TrustConfirmPopup {
                    project_path: path.clone(),
                    dangerous: dangerous_fields(&on_disk),
                });
            }
        }

        Ok(app)
    }

    /// Create an App instance for testing with in-memory databases and TestBackend.
    /// No real terminal, no real filesystem databases, no agent detection.
    #[cfg(feature = "test-mocks")]
    pub fn new_for_test(
        project_path: Option<PathBuf>,
        tmux_ops: Arc<dyn TmuxOperations>,
        git_ops: Arc<dyn GitOperations>,
        git_provider_ops: Arc<dyn GitProviderOperations>,
        agent_registry: Arc<dyn agent::AgentRegistry>,
    ) -> Result<Self> {
        Self::new_for_test_with_flags(
            project_path,
            tmux_ops,
            git_ops,
            git_provider_ops,
            agent_registry,
            crate::FeatureFlags::default(),
        )
    }

    #[cfg(feature = "test-mocks")]
    pub fn new_for_test_with_flags(
        project_path: Option<PathBuf>,
        tmux_ops: Arc<dyn TmuxOperations>,
        git_ops: Arc<dyn GitOperations>,
        git_provider_ops: Arc<dyn GitProviderOperations>,
        agent_registry: Arc<dyn agent::AgentRegistry>,
        flags: crate::FeatureFlags,
    ) -> Result<Self> {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let terminal = ratatui::Terminal::new(AppBackend::Test(backend))?;

        let global_db = Database::open_in_memory_global()?;
        let (db, mode, project_name, tmux_project_name) = if let Some(ref path) = project_path {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("test-project")
                .to_string();
            let db = Database::open_in_memory_project()?;
            (
                Some(db),
                AppMode::Project(path.clone()),
                name.clone(),
                tmux::safe_session_name(&name),
            )
        } else {
            (
                None,
                AppMode::Dashboard,
                "Dashboard".to_string(),
                tmux::safe_session_name("Dashboard"),
            )
        };

        let config = MergedConfig::merge(&GlobalConfig::default(), &ProjectConfig::default());

        let mut app = Self {
            terminal,
            state: AppState {
                mode,
                flags,
                should_quit: false,
                board: BoardState::new(),
                wizard: None,
                config_editor: None,
                help_scroll: None,
                help_max_scroll: Cell::new(0),
                board_page_rows: Cell::new(4),
                project_list_offset: Cell::new(0),
                plugins_filtered_for: None,
                db,
                global_db,
                config,
                project_path,
                project_name,
                tmux_project_name,
                available_agents: vec![],
                tmux_ops,
                // Tests assert what the UI *enqueued*; a broker thread would add
                // timing to something that is a pure translation.
                input_sink: Arc::new(crate::tmux::RecordingSink::new()),
                git_ops,
                git_provider_ops,
                agent_registry,
                sidebar_visible: false,
                sidebar_focused: false,
                projects: vec![],
                selected_project: 0,
                sidebar_all: Vec::new(),
                sidebar_folds: HashMap::new(),
                sidebar_anchor: None,
                show_project_list: false,
                shell_popup: None,
                file_search: None,
                skill_search: None,
                task_ref_search: None,
                task_search: None,
                pr_confirm_popup: None,
                diff_popup: None,
                file_browser: None,
                pr_generation_rx: None,
                voice_engine: Arc::new(crate::voice::SystemVoice),
                voice_hold: crate::voice::hold::HoldDetector::new(),
                voice: None,
                pr_status_popup: None,
                pr_creation_rx: None,
                setup_rx: None,
                done_confirm_popup: None,
                move_confirm_popup: None,
                skip_move_confirm: false,
                delete_confirm_popup: None,
                archive_confirm_popup: None,
                review_confirm_popup: None,
                trust_confirm_popup: None,
                join_confirm_popup: None,
                init_repo_popup: None,
                restart_research_popup: None,
                repo_remove_popup: None,
                repo_add_popup: None,
                phase_status_cache: HashMap::new(),
                last_transition_poll: Instant::now(),
                window_events: Arc::new(AtomicBool::new(false)),
                pane_content_hashes: HashMap::new(),
                blocked_reasons: HashMap::new(),
                trust_blocked: HashSet::new(),
                merge_conflict_checked: HashSet::new(),
                stuck_task_notified: HashSet::new(),
                stuck_task_idle_since: HashMap::new(),
                cached_plugin: None,
                warning_message: None,
                plugin_select_popup: None,
                orchestrator_session: None,
                orchestrator_ready: Arc::new(AtomicBool::new(false)),
                orchestrator_last_content: String::new(),
                orchestrator_stable_since: None,
                orchestrator_last_check: Instant::now(),
                session_refresh_rx: None,
                update_rx: None,
                update_available: None,
                update_popup: None,
                update_install_rx: None,
                deps_satisfied_cache: HashMap::new(),
                dep_counts: HashMap::new(),
                dep_graph_popup: None,
                mobile_popup: None,
                sync_popup: None,
                serve_session: None,
                setup_queue: VecDeque::new(),
                instance_id: uuid::Uuid::new_v4().to_string(),
                workspace: None,
                repo_filter: None,
            },
        };
        app.reload_workspace();
        // The same call the real constructor makes, so a test exercises the
        // first-run path rather than a copy of it.
        app.open_first_run_editor();
        Ok(app)
    }

    /// Swap in a recording sink so a test can assert what the UI enqueued.
    #[cfg(feature = "test-mocks")]
    pub fn set_input_sink(&mut self, sink: Arc<dyn PaneInputSink>) {
        self.state.input_sink = sink;
    }

    /// The event loop.
    ///
    /// It **blocks** on a channel that two threads feed — terminal input and
    /// pane captures — and draws only when something actually changed. The
    /// previous shape polled: `event::poll(interval)` woke the loop on a timer
    /// whether or not anything had happened, and every wake-up redrew the whole
    /// screen and re-parsed the pane capture through `parse_ansi_to_lines`. That
    /// made the poll interval a three-way trade between echo latency, DB
    /// polling rate and idle CPU, so tuning it for the first made the other two
    /// expensive.
    ///
    /// Splitting them makes each one answer to what it is actually for:
    ///
    /// - **latency** is the pane watcher's cadence, and it wakes the loop only
    ///   when the pane it captured differs from the last one it sent;
    /// - **housekeeping** — the DB queue, the session refresh, the spinner — runs
    ///   on its own tick, no faster than it needs to and independent of how fast
    ///   the user types;
    /// - **drawing** happens when state changed, so an idle board with an idle
    ///   popup costs one backstop frame a second.
    pub async fn run(&mut self) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Wake>();
        spawn_terminal_reader(tx.clone());
        let watch = Arc::new(PaneWatch::default());
        spawn_pane_watcher(
            Arc::clone(&watch),
            tx,
            Arc::clone(&self.state.input_sink),
            Arc::clone(&self.state.tmux_ops),
        );

        // The first frame has nothing to be a change from.
        let mut dirty = true;
        let mut last_draw = Instant::now();
        let mut last_housekeeping = Instant::now() - HOUSEKEEPING_TICK;

        while !self.state.should_quit {
            // A missed `dirty` would leave a stale screen until the next
            // keystroke, which is a far worse failure than a wasted frame — so
            // the loop repaints once a second regardless. A backstop, not the
            // mechanism: one frame a second is nothing, and if it is ever what
            // makes the UI look right, something above it is wrong.
            if dirty || last_draw.elapsed() >= REDRAW_BACKSTOP {
                self.draw()?;
                dirty = false;
                last_draw = Instant::now();
            }

            // Point the watcher at whatever popup is open now. Done here rather
            // than at the three sites that open one and the several that close
            // one: this cannot be forgotten by a new call site.
            let (watch_target, watch_depth) = match self.state.shell_popup.as_ref() {
                Some(popup) => (
                    Some(popup.window_name.as_str()),
                    popup_capture_depth(popup.scroll_offset),
                ),
                None => (None, SHELL_POPUP_TAIL_LINES),
            };
            watch.follow(watch_target, watch_depth);

            match rx.recv_timeout(HOUSEKEEPING_TICK) {
                Ok(wake) => {
                    // Typing is the case the fast cadence exists for, so a key
                    // ends the watcher's wait rather than landing in the middle
                    // of a backed-off one.
                    if matches!(wake, Wake::Input(_)) {
                        watch.poke();
                    }
                    dirty |= self.handle_wake(wake)?;
                    // Drain what is already queued: a burst of keystrokes, or a
                    // key and the capture it caused, are one redraw, not four.
                    loop {
                        match rx.try_recv() {
                            Ok(wake) => dirty |= self.handle_wake(wake)?,
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                self.state.should_quit = true;
                                break;
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Both feeder threads are gone; without terminal input there is
                // no way left to quit.
                Err(mpsc::RecvTimeoutError::Disconnected) => self.state.should_quit = true,
            }

            dirty |= self.pump_background_results()?;
            dirty |= self.pump_voice_result();

            if last_housekeeping.elapsed() >= HOUSEKEEPING_TICK {
                last_housekeeping = Instant::now();
                dirty |= self.run_housekeeping();
            }
        }

        watch.stop();
        Ok(())
    }

    /// Apply one wake-up. Returns whether the screen needs redrawing.
    fn handle_wake(&mut self, wake: Wake) -> Result<bool> {
        match wake {
            Wake::Input(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                self.handle_key(key)?;
                Ok(true)
            }
            Wake::Input(Event::Paste(text)) => {
                self.handle_paste(text)?;
                Ok(true)
            }
            Wake::Input(Event::Resize(..)) => Ok(true),
            Wake::Input(_) => Ok(false),
            Wake::Pane {
                window,
                content,
                lines,
                metrics,
                cursor_line,
            } => {
                let Some(popup) = self.state.shell_popup.as_mut() else {
                    return Ok(false);
                };
                // A capture for a popup that has since closed or switched panes
                // is not this popup's content.
                if popup.window_name != window {
                    return Ok(false);
                }
                // The watcher already suppresses unchanged captures; this also
                // covers the first one after a popup seeded its own content
                // synchronously at open time.
                if popup.cached_content == content && popup.metrics == metrics {
                    return Ok(false);
                }
                popup.set_content(content, lines, cursor_line);
                popup.metrics = metrics;
                Ok(true)
            }
        }
    }

    /// Collect anything the background threads have finished. Returns whether
    /// any of it changed what is on screen.
    fn pump_background_results(&mut self) -> Result<bool> {
        let mut changed = false;

        // Repo sync results. A run that finishes with its overlay hidden says
        // so in the header, since nothing else would.
        if let Some(popup) = self.state.sync_popup.as_mut() {
            let was_running = !popup.finished();
            if popup.pump() {
                changed = true;
                if was_running && popup.finished() && !popup.visible {
                    self.state.warning_message = Some((popup.summary(), Instant::now()));
                }
            }
        }

        // Check for PR generation completion
        if let Some(ref rx) = self.state.pr_generation_rx {
            if let Ok((pr_title, pr_body)) = rx.try_recv() {
                if let Some(ref mut popup) = self.state.pr_confirm_popup {
                    popup.pr_title = pr_title;
                    popup.pr_body = pr_body;
                    popup.generating = false;
                }
                self.state.pr_generation_rx = None;
                changed = true;
            }
        }

        // Check for PR creation completion
        if let Some(ref rx) = self.state.pr_creation_rx {
            if let Ok(result) = rx.try_recv() {
                self.state.pr_creation_rx = None;
                self.finish_pr_result(result);
                self.refresh_tasks()?;
                changed = true;
            }
        }

        // Check for worktree setup completion
        if let Some(ref rx) = self.state.setup_rx {
            if let Ok(result) = rx.try_recv() {
                self.state.setup_rx = None;
                if let Some(err) = result.error {
                    self.state.warning_message = Some((err, Instant::now()));
                } else {
                    if let Some(warning) = result.warning {
                        self.state.warning_message = Some((warning, Instant::now()));
                    }
                    // Update task with worktree info from background setup
                    if let Some(db) = &self.state.db {
                        if let Ok(Some(mut task)) = db.get_task(&result.task_id) {
                            task.session_name = Some(result.session_name);
                            task.worktree_path = Some(result.worktree_path);
                            task.branch_name = Some(result.branch_name);
                            task.agent = result.agent;
                            task.plugin = result.plugin;
                            if task.profile.is_none() {
                                task.profile = result.profile;
                            }
                            if let Some(status) = result.new_status {
                                task.status = status;
                            }
                            task.updated_at = chrono::Utc::now();
                            let _ = db.update_task(&task);
                        }
                    }
                    self.refresh_tasks()?;
                }
                // This setup finished; start the next queued batch task (if any).
                self.try_start_next_queued_setup()?;
                changed = true;
            }
        }

        // Apply results from background session refresh (non-blocking)
        if let Some(ref rx) = self.state.session_refresh_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.state.session_refresh_rx = None;
                    self.apply_session_refresh(result);
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // Thread panicked or dropped sender — clear to allow future spawns
                    self.state.session_refresh_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        // Release check result (arrives once, then the channel is dropped)
        if let Some(ref rx) = self.state.update_rx {
            match rx.try_recv() {
                Ok(info) => {
                    self.state.update_rx = None;
                    self.state.update_available = info;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.state.update_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        // Result of an install started from the update popup
        if let Some(ref rx) = self.state.update_install_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.state.update_install_rx = None;
                    if let Some(popup) = self.state.update_popup.as_mut() {
                        popup.installing = false;
                        popup.status = Some(match result {
                            Ok(msg) => msg,
                            Err(e) => format!("failed: {e}"),
                        });
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.state.update_install_rx = None;
                    if let Some(popup) = self.state.update_popup.as_mut() {
                        popup.installing = false;
                        popup.status = Some("failed: the update thread stopped".to_string());
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        Ok(changed)
    }

    /// Periodic work, on its own tick rather than once per wake-up.
    ///
    /// Running these per loop iteration would tie their rate to how fast the
    /// user happens to be typing — `process_transition_requests` queries SQLite.
    /// Returns whether anything on screen moved.
    fn run_housekeeping(&mut self) -> bool {
        let mut changed = false;
        let now = Instant::now();

        changed |= self.poll_voice_release(now);

        // Process MCP transition requests from the command queue, on their own
        // interval: this is a SQLite query, and housekeeping's tick is faster
        // than a queued transition needs.
        if now.duration_since(self.state.last_transition_poll) >= TRANSITION_POLL_INTERVAL {
            self.state.last_transition_poll = now;
            if let Err(e) = self.process_transition_requests() {
                tracing::warn!(error = %e, "failed to process transition requests");
            }
            // Notice a served board whose child has died — a taken port, or a
            // tunnel the provider refused. Without this the overlay keeps
            // showing a QR for a server that is gone, which is the worst of
            // both: it looks fine and nothing works.
            if self.state.serve_session.is_some() {
                if let Some(popup) = self.state.mobile_popup.as_mut() {
                    if popup.poll_session(&mut self.state.serve_session) {
                        changed = true;
                    }
                } else if self
                    .state
                    .serve_session
                    .as_mut()
                    .and_then(|s| s.check())
                    .is_some()
                {
                    // Overlay closed, so there is nowhere to show a message —
                    // but the dead session must still be dropped, or `s` would
                    // report "stopped serving" for something already gone.
                    self.state.serve_session = None;
                }
            }

            // Beat on the same tick, because it answers a question about
            // exactly this loop: something out of process can enqueue a
            // transition whenever, but only a running TUI drains the queue.
            if let Some(path) = &self.state.project_path {
                let _ = self
                    .state
                    .global_db
                    .beat_tui_heartbeat(&path.to_string_lossy());
            }
        }

        // tmux said a window closed. The refresh is what turns that into an
        // `Exited` card, and its per-task cache would otherwise hold the old
        // status for up to `PHASE_STATUS_CACHE_TTL` — so age the cache out and
        // let the refresh below run now.
        if self.state.window_events.swap(false, Ordering::Relaxed) {
            self.expire_phase_status_cache();
        }

        // Spawn background refresh if not already running and cache expired.
        self.maybe_spawn_session_refresh();

        // Nothing on the board animates any more: every indicator is static, so
        // an idle board asks for no frame at all between real changes.

        // Deliver queued notifications to orchestrator when idle
        self.deliver_orchestrator_notifications();

        // Clear expired warning messages
        if let Some((_, created)) = &self.state.warning_message {
            if created.elapsed() >= WARNING_MESSAGE_TTL {
                self.state.warning_message = None;
                changed = true;
            }
        }

        changed
    }

    /// Make every cached phase status look stale, so the next refresh re-checks
    /// every task rather than waiting out its per-task TTL.
    ///
    /// The timestamps are aged rather than the entries dropped: the previous
    /// status is what decides `was_ready`, and losing it would suppress the
    /// "newly ready" notification for a task that had just finished.
    fn expire_phase_status_cache(&mut self) {
        let Some(stale) = Instant::now().checked_sub(PHASE_STATUS_CACHE_TTL) else {
            return;
        };
        for (_, ts) in self.state.phase_status_cache.values_mut() {
            *ts = stale;
        }
    }

    pub fn draw(&mut self) -> Result<()> {
        let state = &self.state;
        self.terminal.draw(|frame| {
            let area = frame.area();

            match &state.mode {
                AppMode::Dashboard => Self::draw_dashboard(state, frame, area),
                AppMode::Project(_) => Self::draw_board(state, frame, area),
            }
        })?;

        Ok(())
    }

    fn draw_board(state: &AppState, frame: &mut Frame, area: Rect) {
        // Main layout with optional sidebar
        let main_chunks = if state.sidebar_visible {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(25), // Sidebar
                    Constraint::Min(0),     // Main content
                ])
                .split(area)
        } else {
            // No sidebar - use full area
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(0)])
                .split(area)
        };

        // Draw sidebar if visible
        if state.sidebar_visible {
            Self::draw_sidebar(state, frame, main_chunks[0]);
        }

        let content_area = if state.sidebar_visible {
            main_chunks[1]
        } else {
            main_chunks[0]
        };

        let styles = TuiStyles::from_theme(&state.config.theme);

        // Main layout: compact application bar, board, contextual command bar.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // Header + divider
                Constraint::Min(0),    // Board
                Constraint::Length(2), // Divider + footer
            ])
            .split(content_area);

        // Header
        let plugin_label = state.config.workflow_plugin.as_deref().unwrap_or("agtx");
        let header_name = match (&state.workspace, &state.repo_filter) {
            (Some(ws), Some(rel)) => {
                let repo = ws.repo(rel).map_or(rel.as_str(), |r| r.name.as_str());
                format!("{} \u{203a} {}", state.project_name, repo)
            }
            _ => state.project_name.clone(),
        };
        let left = Span::styled(
            format!("  {}", header_name),
            Style::default().fg(styles.text).bold(),
        );
        let mut right_spans: Vec<Span> = Vec::new();
        if state.flags.experimental {
            let orch_active = state.orchestrator_session.is_some();
            if orch_active {
                right_spans.push(Span::styled("● ", Style::default().fg(Color::Green)));
                right_spans.push(Span::styled(
                    "orchestrator ",
                    Style::default().fg(Color::Green),
                ));
            }
            right_spans.push(Span::styled(
                "[O] ",
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            ));
        }
        if let Some(ref update) = state.update_available {
            // color_selected, not a warning color: this is an affordance, not a
            // fault. `[u]` is the discovery point — the footer is already dense
            // enough that another hint there would be lost.
            right_spans.push(Span::styled(
                format!("⬆ {} ", update.latest),
                Style::default().fg(hex_to_color(&state.config.theme.color_selected)),
            ));
            right_spans.push(Span::styled(
                "[u] ",
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            ));
        }
        // The board's default profile: the account new sessions launch under.
        if let Some(profile) = state.config.default_profile.as_deref() {
            right_spans.push(Span::styled(
                format!("@{} ", profile),
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            ));
        }
        right_spans.extend([
            Span::styled(
                format!("{} ", plugin_label),
                Style::default().fg(hex_to_color(&state.config.theme.color_accent)),
            ),
            Span::styled(
                "[P] ",
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            ),
        ]);
        let mut left_len = header_name.chars().count() + 2;
        // Character count, not byte count: the update notice's "⬆" is 3 bytes
        // and one column, and a byte-based width would over-pad the header.
        let right_len: usize = right_spans.iter().map(|s| s.content.chars().count()).sum();
        // Board-wide per-status counts: the sum of the column headers' breakdowns,
        // over all five columns (not only the ones wide enough to be drawn).
        // Dropped whole when it would crowd the right-side affordances.
        let mut total = PhaseCounts::default();
        for i in 0..TaskStatus::columns().len() {
            total += PhaseCounts::tally(
                state.board.visible_in_column(i),
                &state.phase_status_cache,
            );
        }
        let mut spans = vec![left];
        let stats = phase_count_spans(&total, &state.config.theme);
        if !stats.is_empty() {
            let stats_len = 3 + spans_width(&stats);
            if left_len + stats_len + right_len + 2 <= chunks[0].width as usize {
                spans.push(Span::raw("   "));
                spans.extend(stats);
                left_len += stats_len;
            }
        }
        let padding = (chunks[0].width as usize).saturating_sub(left_len + right_len + 2);
        spans.push(Span::raw(" ".repeat(padding)));
        spans.extend(right_spans);
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                height: 1,
                ..chunks[0]
            },
        );
        frame.render_widget(
            Paragraph::new("─".repeat(chunks[0].width as usize)).style(styles.muted()),
            Rect {
                y: chunks[0].y + 1,
                height: 1,
                ..chunks[0]
            },
        );

        // Keep cards usable on narrow terminals by showing a window around the
        // selected column. Navigation still spans all five workflow columns.
        let visible_range = visible_column_range(state.board.selected_column, chunks[1].width);
        let mut constraints = Vec::new();
        for slot in 0..visible_range.len() {
            if slot > 0 {
                constraints.push(Constraint::Length(1));
            }
            constraints.push(Constraint::Ratio(1, visible_range.len() as u32));
        }
        let board_areas = Layout::horizontal(constraints).split(chunks[1]);
        state.board_page_rows.set(
            (chunks[1].height.saturating_sub(2) / card_height_for_width(board_areas[0].width).max(1))
                .max(1) as usize,
        );

        let statuses = TaskStatus::columns();
        if state.board.has_epic_lanes() {
            Self::draw_lanes(state, frame, chunks[1], &board_areas, visible_range);
        } else {
            let roles = Self::selected_dep_roles(state);
            for (slot, i) in visible_range.enumerate() {
                let status = &statuses[i];
                let column_area = board_areas[slot * 2];
                let tasks: Vec<&Task> = state.board.visible_in_column(i);

                let is_selected_column = state.board.selected_column == i;

                Self::draw_column_header(
                    frame,
                    styles,
                    column_area,
                    *status,
                    tasks.len(),
                    phase_count_spans(
                        &PhaseCounts::tally(tasks.iter().copied(), &state.phase_status_cache),
                        &state.config.theme,
                    ),
                    is_selected_column,
                );

                let inner_area = Rect {
                    y: column_area.y + 2,
                    height: column_area.height.saturating_sub(2),
                    ..column_area
                };
                let card_height = card_height_for_width(inner_area.width);
                let max_visible_cards = (inner_area.height / card_height).max(1) as usize;

                // Calculate scroll offset to keep selected task visible
                let scroll_offset = if is_selected_column && tasks.len() > max_visible_cards {
                    let selected = state.board.selected_row;
                    if selected >= max_visible_cards {
                        selected - max_visible_cards + 1
                    } else {
                        0
                    }
                } else {
                    0
                };

                // Check if we need a scrollbar
                let needs_scrollbar = tasks.len() > max_visible_cards;
                // Render task cards with scroll offset
                let visible_tasks: Vec<_> = tasks
                    .iter()
                    .skip(scroll_offset)
                    .take(max_visible_cards)
                    .collect();
                for (j, task) in visible_tasks.iter().enumerate() {
                    let actual_index = scroll_offset + j;
                    let is_selected = is_selected_column && state.board.selected_row == actual_index;

                    let card_area = Rect {
                        x: inner_area.x,
                        y: inner_area.y + (j as u16 * card_height),
                        width: if needs_scrollbar {
                            inner_area.width.saturating_sub(1)
                        } else {
                            inner_area.width
                        },
                        height: card_height
                            .min(inner_area.height.saturating_sub(j as u16 * card_height)),
                    };

                    if card_area.height < 3 {
                        break;
                    }

                    Self::draw_task_card(
                        frame,
                        task,
                        card_area,
                        is_selected,
                        &state.config.theme,
                        state.phase_status_cache.get(&task.id),
                        Self::card_deps(state, task, &roles),
                        state.workspace.is_some() && state.repo_filter.is_none(),
                    );
                }

                if tasks.is_empty() {
                    let empty = if is_selected_column {
                        "  No tasks · [o] new"
                    } else {
                        "  No tasks"
                    };
                    frame.render_widget(Paragraph::new(empty).style(styles.muted()), inner_area);
                }

                // Draw scrollbar if needed
                if needs_scrollbar {
                    let scrollbar_area = Rect {
                        x: inner_area.x + inner_area.width - 1,
                        y: inner_area.y,
                        width: 1,
                        height: inner_area.height,
                    };

                    let scrollbar_height = inner_area.height as usize;
                    if let Some((thumb_pos, thumb_height)) = board_scrollbar_metrics(
                        tasks.len(),
                        max_visible_cards,
                        scroll_offset,
                        scrollbar_height,
                    ) {
                        for y in 0..scrollbar_height {
                            let is_thumb = y >= thumb_pos && y < thumb_pos + thumb_height;
                            let (glyph, style) = if is_thumb {
                                ("┃", Style::default().fg(styles.selected).bold())
                            } else {
                                ("│", styles.muted())
                            };
                            frame.render_widget(
                                Paragraph::new(glyph).style(style),
                                Rect {
                                    x: scrollbar_area.x,
                                    y: scrollbar_area.y + y as u16,
                                    width: 1,
                                    height: 1,
                                },
                            );
                        }
                    }
                }
            }
        }

        // Footer with help (or transient warning)
        let has_cyclic_plugin = state
            .board
            .selected_task()
            .and_then(|t| t.plugin.as_ref())
            .and_then(|name| WorkflowPlugin::load(name, state.project_path.as_deref()).ok())
            .is_some_and(|p| p.cyclic);
        // A Done epic only archives: it gets the Done column's footer.
        let epic_focused = state
            .board
            .selected_task()
            .is_some_and(|t| t.is_epic() && t.status != TaskStatus::Done);
        let board_footer =
            if epic_focused && state.wizard_step().is_none() && !state.sidebar_focused {
                with_sync_hint(EPIC_FOOTER, state.workspace.is_some())
            } else if state.wizard_step().is_none() && state.sidebar_focused {
                let kind = state.projects.get(state.selected_project).map(|p| &p.kind);
                with_sync_hint(
                    sidebar_footer_text(SidebarRow::of(kind)),
                    state.workspace.is_some(),
                )
            } else {
                build_footer_text(
                    state.wizard_step(),
                    state.sidebar_focused,
                    state.board.selected_column,
                    has_cyclic_plugin,
                    state.config.fullscreen_on_enter,
                    state.workspace.is_some(),
                )
            };
        let (footer_text, footer_style) = if let Some((ref msg, created)) = state.warning_message {
            if created.elapsed() < std::time::Duration::from_secs(5) {
                (msg.clone(), Style::default().fg(Color::Yellow))
            } else {
                (
                    board_footer.clone(),
                    Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
                )
            }
        } else {
            (
                board_footer,
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            )
        };

        frame.render_widget(
            Paragraph::new("─".repeat(chunks[2].width as usize)).style(styles.muted()),
            Rect {
                height: 1,
                ..chunks[2]
            },
        );
        let footer_line = if footer_style.fg == Some(Color::Yellow) {
            Line::from(Span::styled(
                format!("  {}", footer_text.trim()),
                footer_style,
            ))
        } else {
            styled_footer(&footer_text, styles)
        };
        frame.render_widget(
            Paragraph::new(footer_line).alignment(Alignment::Center),
            Rect {
                y: chunks[2].y + 1,
                height: 1,
                ..chunks[2]
            },
        );

        // The task wizard overlay
        if let Some(ref wizard) = state.wizard {
            let input_area = centered_rect(60, 60, area);
            draw_wizard(state, wizard, frame, input_area);

            // Search dropdowns (only in InputDescription mode)
            if wizard.step() == WizardStep::Prompt {
                // File search dropdown
                if let Some(ref search) = state.file_search {
                    if !search.matches.is_empty() {
                        let dropdown_height = (search.matches.len() as u16 + 2).min(12);
                        let dropdown_area = Rect {
                            x: input_area.x + 2,
                            y: input_area.y + input_area.height,
                            width: input_area.width.saturating_sub(4),
                            height: dropdown_height,
                        };
                        let dropdown_area = if dropdown_area.y + dropdown_area.height > area.height
                        {
                            Rect {
                                y: input_area.y.saturating_sub(dropdown_height),
                                ..dropdown_area
                            }
                        } else {
                            dropdown_area
                        };

                        frame.render_widget(Clear, dropdown_area);
                        let file_selected_color = hex_to_color(&state.config.theme.color_selected);
                        let items: Vec<ListItem> = search
                            .matches
                            .iter()
                            .enumerate()
                            .map(|(i, path)| {
                                let style = if i == search.selected {
                                    Style::default().bg(file_selected_color).fg(Color::Black)
                                } else {
                                    Style::default().fg(Color::White)
                                };
                                ListItem::new(format!(" {} ", path)).style(style)
                            })
                            .collect();
                        let list = List::new(items).block(
                            Block::default()
                                .title(" Files [↑↓] select [Tab/Enter] insert [Esc] cancel ")
                                .borders(Borders::ALL)
                                .border_style(Style::default().fg(Color::Cyan)),
                        );
                        frame.render_widget(list, dropdown_area);
                    }
                }

                // Skill search dropdown
                if let Some(ref search) = state.skill_search {
                    if !search.matches.is_empty() {
                        let dropdown_height = (search.matches.len() as u16 + 2).min(12);
                        let dropdown_area = Rect {
                            x: input_area.x + 2,
                            y: input_area.y + input_area.height,
                            width: input_area.width.saturating_sub(4),
                            height: dropdown_height,
                        };
                        let dropdown_area = if dropdown_area.y + dropdown_area.height > area.height
                        {
                            Rect {
                                y: input_area.y.saturating_sub(dropdown_height),
                                ..dropdown_area
                            }
                        } else {
                            dropdown_area
                        };

                        frame.render_widget(Clear, dropdown_area);
                        let skill_sel_color = hex_to_color(&state.config.theme.color_selected);
                        let accent = hex_to_color(&state.config.theme.color_accent);
                        let dim = hex_to_color(&state.config.theme.color_dimmed);
                        let items: Vec<ListItem> = search
                            .matches
                            .iter()
                            .enumerate()
                            .map(|(i, entry)| {
                                let (style, cmd_style, dsc_style) = if i == search.selected {
                                    let s = Style::default().bg(skill_sel_color).fg(Color::Black);
                                    (s, s, s)
                                } else {
                                    (
                                        Style::default(),
                                        Style::default().fg(accent),
                                        Style::default().fg(dim),
                                    )
                                };
                                let cmd_padded = format!(" {:<24}", entry.command);
                                ListItem::new(Line::from(vec![
                                    Span::styled(cmd_padded, cmd_style),
                                    Span::styled(&entry.description, dsc_style),
                                ]))
                                .style(style)
                            })
                            .collect();
                        let list = List::new(items).block(
                            Block::default()
                                .title(" Skills [↑↓] select [Tab/Enter] insert [Esc] cancel ")
                                .borders(Borders::ALL)
                                .border_style(Style::default().fg(Color::Cyan)),
                        );
                        frame.render_widget(list, dropdown_area);
                    }
                }

                // Task reference search dropdown
                if let Some(ref search) = state.task_ref_search {
                    if !search.matches.is_empty() {
                        let dropdown_height = (search.matches.len() as u16 + 2).min(12);
                        let dropdown_area = Rect {
                            x: input_area.x + 2,
                            y: input_area.y + input_area.height,
                            width: input_area.width.saturating_sub(4),
                            height: dropdown_height,
                        };
                        let dropdown_area = if dropdown_area.y + dropdown_area.height > area.height
                        {
                            Rect {
                                y: input_area.y.saturating_sub(dropdown_height),
                                ..dropdown_area
                            }
                        } else {
                            dropdown_area
                        };

                        frame.render_widget(Clear, dropdown_area);
                        let task_sel_color = hex_to_color(&state.config.theme.color_selected);
                        let accent = hex_to_color(&state.config.theme.color_accent);
                        let dim = hex_to_color(&state.config.theme.color_dimmed);
                        let items: Vec<ListItem> = search
                            .matches
                            .iter()
                            .enumerate()
                            .map(|(i, (_, title, status))| {
                                let (style, title_style, status_style) = if i == search.selected {
                                    let s = Style::default().bg(task_sel_color).fg(Color::Black);
                                    (s, s, s)
                                } else {
                                    (
                                        Style::default(),
                                        Style::default().fg(accent),
                                        Style::default().fg(dim),
                                    )
                                };
                                let status_badge = format!("  [{}]", status.as_str());
                                ListItem::new(Line::from(vec![
                                    Span::styled(format!(" {}", title), title_style),
                                    Span::styled(status_badge, status_style),
                                ]))
                                .style(style)
                            })
                            .collect();
                        let list = List::new(items).block(
                            Block::default()
                                .title(" Tasks [↑↓] select [Tab/Enter] insert [Esc] cancel ")
                                .borders(Borders::ALL)
                                .border_style(Style::default().fg(Color::Cyan)),
                        );
                        frame.render_widget(list, dropdown_area);
                    }
                }
            }
        }

        // Shell popup overlay
        if let Some(popup) = &state.shell_popup {
            Self::draw_shell_popup(popup, frame, area, &state.config.theme);
        }

        // Task search popup
        if let Some(ref search) = state.task_search {
            let popup_area = centered_rect(50, 50, area);
            frame.render_widget(Clear, popup_area);

            let popup_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3), // Search input
                    Constraint::Min(0),    // Results
                ])
                .split(popup_area);

            let selected_color = hex_to_color(&state.config.theme.color_selected);

            // Search input
            let input = Paragraph::new(format!(" 🔍 {}█", search.query))
                .style(Style::default().fg(selected_color))
                .block(
                    Block::default()
                        .title(" Search Tasks ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(selected_color)),
                );
            frame.render_widget(input, popup_chunks[0]);

            // Results list
            let items: Vec<ListItem> = search
                .matches
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let (title, status) = (&m.title, &m.status);
                    let is_selected = i == search.selected;
                    let style = if is_selected {
                        Style::default().bg(selected_color).fg(Color::Black)
                    } else {
                        Style::default().fg(Color::White)
                    };

                    let status_icon = match status {
                        TaskStatus::Backlog => "📋",
                        TaskStatus::Planning => "📝",
                        TaskStatus::Running => "⚡",
                        TaskStatus::Review => "👀",
                        TaskStatus::Done => "✅",
                    };

                    // A hit outside the title says where it came from, so a
                    // result whose title looks unrelated is explained.
                    let via = match m.via {
                        TaskMatchVia::Title => "",
                        TaskMatchVia::Description => "· in description ",
                        TaskMatchVia::Id => "· id ",
                    };
                    let via_style = if is_selected {
                        style
                    } else {
                        Style::default().fg(hex_to_color(&state.config.theme.color_dimmed))
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" {} {} ", status_icon, title), style),
                        Span::styled(via, via_style),
                    ]))
                    .style(style)
                })
                .collect();

            let list = List::new(items).block(
                Block::default()
                    .title(" [↑↓] select [Enter] jump [Esc] cancel ")
                    .borders(Borders::ALL)
                    .border_style(
                        Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
                    ),
            );
            frame.render_widget(list, popup_chunks[1]);
        }

        // PR confirmation popup
        if let Some(ref popup) = state.pr_confirm_popup {
            let popup_area = centered_rect(80, 80, area);
            frame.render_widget(Clear, popup_area);

            // Show loading state while generating
            if popup.generating {
                let main_block = Block::default()
                    .title(" Create Pull Request ")
                    .borders(Borders::ALL)
                    .border_style(
                        Style::default().fg(hex_to_color(&state.config.theme.color_selected)),
                    );
                frame.render_widget(main_block, popup_area);

                // Spinner animation based on frame count
                let spinner_chars = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let spinner_idx = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    / 100) as usize
                    % spinner_chars.len();
                let spinner = spinner_chars[spinner_idx];

                let loading_text = format!(
                    "{} Generating PR description with {}...",
                    spinner, popup.agent
                );
                let loading = Paragraph::new(loading_text)
                    .style(Style::default().fg(Color::Cyan))
                    .alignment(ratatui::layout::Alignment::Center);

                // Center vertically within the popup
                let inner = popup_area.inner(ratatui::layout::Margin {
                    horizontal: 2,
                    vertical: popup_area.height.saturating_sub(3) / 2,
                });
                frame.render_widget(loading, inner);
            } else {
                let popup_chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3), // Title input
                        Constraint::Min(0),    // Body input
                        Constraint::Length(1), // Help line
                    ])
                    .margin(1)
                    .split(popup_area);

                // Main border
                let main_block = Block::default()
                    .title(" Create Pull Request ")
                    .borders(Borders::ALL)
                    .border_style(
                        Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)),
                    );
                frame.render_widget(main_block, popup_area);

                // Title input
                let title_style = if popup.editing_title {
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected))
                } else {
                    Style::default().fg(Color::White)
                };
                let title_border = if popup.editing_title {
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected))
                } else {
                    Style::default().fg(hex_to_color(&state.config.theme.color_dimmed))
                };
                let title_cursor = if popup.editing_title { "█" } else { "" };
                let title_input = Paragraph::new(format!("{}{}", popup.pr_title, title_cursor))
                    .style(title_style)
                    .block(
                        Block::default()
                            .title(" Title ")
                            .borders(Borders::ALL)
                            .border_style(title_border),
                    );
                frame.render_widget(title_input, popup_chunks[0]);

                // Body input
                let body_style = if !popup.editing_title {
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected))
                } else {
                    Style::default().fg(Color::White)
                };
                let body_border = if !popup.editing_title {
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected))
                } else {
                    Style::default().fg(hex_to_color(&state.config.theme.color_dimmed))
                };
                let body_cursor = if !popup.editing_title { "█" } else { "" };
                let body_text = format!("{}{}", popup.pr_body, body_cursor);
                // Wrapped here rather than by the Paragraph, so the line count the
                // scroll is computed from is the one drawn.
                let body_area = popup_chunks[1];
                let wrap_width = body_area.width.saturating_sub(2) as usize;
                let visible = body_area.height.saturating_sub(2);
                let lines: Vec<Line<'static>> = body_text
                    .split('\n')
                    .flat_map(|l| wrap_spans(vec![Span::raw(l.to_string())], wrap_width))
                    .collect();
                let max_scroll =
                    u16::try_from(lines.len()).unwrap_or(u16::MAX).saturating_sub(visible);
                popup.body_view.set((max_scroll, visible));
                let scroll = popup.body_scroll.unwrap_or(max_scroll).min(max_scroll);
                let scroll_hint = if max_scroll > 0 {
                    format!(" Description ({}/{}) ", scroll, max_scroll)
                } else {
                    " Description ".to_string()
                };
                let body_input = Paragraph::new(lines)
                    .style(body_style)
                    .scroll((scroll, 0))
                    .block(
                        Block::default()
                            .title(scroll_hint)
                            .borders(Borders::ALL)
                            .border_style(body_border),
                    );
                frame.render_widget(body_input, body_area);

                // Help line
                let help = Paragraph::new(
                    " [Tab] switch field  [PgUp/PgDn] scroll  [Ctrl+s] create PR  [Esc] cancel ",
                )
                    .style(Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)));
                frame.render_widget(help, popup_chunks[2]);
            }
        }

        // PR creation status popup (loading/success/error)
        if let Some(ref popup) = state.pr_status_popup {
            let popup_area = centered_rect(50, 20, area);
            frame.render_widget(Clear, popup_area);

            let (title, border_color) = match popup.status {
                PrCreationStatus::Creating => (
                    " Creating Pull Request ",
                    hex_to_color(&state.config.theme.color_selected),
                ),
                PrCreationStatus::Pushing => (
                    " Pushing Changes ",
                    hex_to_color(&state.config.theme.color_selected),
                ),
                PrCreationStatus::Success => (" Pull Request Created ", Color::Green),
                PrCreationStatus::Error => (" Error Creating PR ", Color::Red),
            };

            let main_block = Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_color));
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });

            match popup.status {
                PrCreationStatus::Creating => {
                    let spinner_chars = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let spinner_idx = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        / 100) as usize
                        % spinner_chars.len();
                    let spinner = spinner_chars[spinner_idx];

                    let text = format!("{} Pushing branch and creating PR...", spinner);
                    let content = Paragraph::new(text)
                        .style(Style::default().fg(Color::Cyan))
                        .alignment(ratatui::layout::Alignment::Center);
                    frame.render_widget(content, inner);
                }
                PrCreationStatus::Pushing => {
                    let spinner_chars = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let spinner_idx = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        / 100) as usize
                        % spinner_chars.len();
                    let spinner = spinner_chars[spinner_idx];

                    let text = format!("{} PR exists. Pushing changes...", spinner);
                    let content = Paragraph::new(text)
                        .style(Style::default().fg(Color::Cyan))
                        .alignment(ratatui::layout::Alignment::Center);
                    frame.render_widget(content, inner);
                }
                PrCreationStatus::Success => {
                    let url = popup.pr_url.as_deref().unwrap_or("unknown");
                    // Check if this was a push to existing PR or new PR creation
                    let message = if url.starts_with("http") {
                        format!("Success!\n\n{}\n\n[Enter] to close", url)
                    } else {
                        format!("{}\n\n[Enter] to close", url)
                    };
                    let content = Paragraph::new(message)
                        .style(Style::default().fg(Color::Green))
                        .alignment(ratatui::layout::Alignment::Center);
                    frame.render_widget(content, inner);
                }
                PrCreationStatus::Error => {
                    let err = popup.error_message.as_deref().unwrap_or("Unknown error");
                    let text = format!("Failed to create PR:\n\n{}\n\n[Enter] to close", err);
                    let content = Paragraph::new(text)
                        .style(Style::default().fg(Color::Red))
                        .alignment(ratatui::layout::Alignment::Center)
                        .wrap(Wrap { trim: false });
                    frame.render_widget(content, inner);
                }
            }
        }

        // Done confirmation popup
        if let Some(ref popup) = state.done_confirm_popup {
            let popup_area = centered_rect(50, 25, area);
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Move to Done? ")
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected)),
                );
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });
            let text = match popup.pr_state {
                DoneConfirmPrState::Open => format!(
                    "PR #{} is still open.\n\nAre you sure you want to move this task to Done?\n\nWorktree will be deleted, tmux coding session killed.\nBranch kept locally.\n\n[y] Yes, move to Done    [n/Esc] Cancel",
                    popup.pr_number
                ),
                DoneConfirmPrState::Merged => format!(
                    "PR #{} was merged.\n\nWorktree will be deleted, tmux coding session killed.\nBranch kept locally.\n\n[y] Yes, move to Done    [n/Esc] Cancel",
                    popup.pr_number
                ),
                DoneConfirmPrState::Closed => format!(
                    "PR #{} was closed.\n\nWorktree will be deleted, tmux coding session killed.\nBranch kept locally.\n\n[y] Yes, move to Done    [n/Esc] Cancel",
                    popup.pr_number
                ),
                DoneConfirmPrState::Unknown => format!(
                    "PR #{} state unknown.\n\nAre you sure you want to move this task to Done?\n\nWorktree will be deleted, tmux coding session killed.\nBranch kept locally.\n\n[y] Yes, move to Done    [n/Esc] Cancel",
                    popup.pr_number
                ),
                DoneConfirmPrState::UncommittedChanges => String::from(
                    "There are uncommitted changes in the worktree.\n\nAre you sure you want to move this task to Done?\n\nUncommitted changes will be lost.\nWorktree will be deleted, tmux coding session killed.\nBranch kept locally.\n\n[y] Yes, move to Done    [n/Esc] Cancel"
                ),
            };
            let content = Paragraph::new(text)
                .style(Style::default().fg(Color::White))
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        // Move confirmation popup (phase incomplete)
        if let Some(ref popup) = state.move_confirm_popup {
            let popup_area = centered_rect(50, 20, area);
            frame.render_widget(Clear, popup_area);

            let phase_name = match popup.from_status {
                TaskStatus::Planning => "Planning",
                TaskStatus::Running => "Running",
                TaskStatus::Review => "Review",
                _ => "Current",
            };
            let main_block = Block::default()
                .title(format!(" {} Phase Incomplete ", phase_name))
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected)),
                );
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });
            let text = format!(
                "The agent is still working and the {} artifact\nhas not been created yet.\n\nAre you sure you want to move this task to {}?\n\n[y] Yes, move    [n/Esc] Cancel",
                phase_name.to_lowercase(),
                popup.to_status.display_name()
            );
            let content = Paragraph::new(text)
                .style(Style::default().fg(Color::White))
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        // Delete confirmation popup
        if let Some(ref popup) = state.delete_confirm_popup {
            let popup_area = centered_rect(50, 25, area);
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Delete Task? ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red));
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });
            let children_note = match popup.child_count {
                0 => String::new(),
                1 => "\n\nIts 1 child task is kept, without an epic.".to_string(),
                n => format!("\n\nIts {n} child tasks are kept, without an epic."),
            };
            let text = format!(
                "Are you sure you want to delete:\n\n\"{}\"\n\nThis will also remove the worktree and tmux session.{}\n\n[y] Yes, delete    [n/Esc] Cancel",
                popup.task_title, children_note
            );
            let content = Paragraph::new(text)
                .style(Style::default().fg(Color::White))
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        // Archive confirmation popup
        if let Some(ref popup) = state.archive_confirm_popup {
            let popup_area = centered_rect(50, 25, area);
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Archive? ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow));
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });
            let text = format!(
                "Archive {}?\n\nArchived tasks leave the board; the rows are kept for references and history.\n\n[y] Yes, archive    [n/Esc] Cancel",
                popup.label
            );
            let content = Paragraph::new(text)
                .style(Style::default().fg(Color::White))
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        // Review confirmation popup (ask if user wants to create PR)
        if let Some(ref popup) = state.review_confirm_popup {
            let popup_area = centered_rect(50, 25, area);
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Move to Review ")
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)),
                );
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 2,
            });
            let text = match &popup.nothing_to_pr {
                Some(base) => format!(
                    "Moving task to Review:\n\n\"{}\"\n\nNo commits ahead of {base}: there is nothing to open a Pull Request for.\n\n[n] Move to Review    [Esc] Cancel",
                    popup.task_title
                ),
                None => format!(
                    "Moving task to Review:\n\n\"{}\"\n\nDo you want to create a Pull Request?\n\n[y] Yes, create PR    [n] No, just move    [Esc] Cancel",
                    popup.task_title
                ),
            };
            let content = Paragraph::new(text)
                .style(Style::default().fg(Color::White))
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        if let Some(ref popup) = state.restart_research_popup {
            let lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    format!("Restart research on \"{}\"?", popup.task_title),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from(String::new()),
                Line::from("The current agent session is closed. The worktree and its files".to_string()),
                Line::from("are kept; init scripts and copy_files are not run again.".to_string()),
                Line::from(String::new()),
                Line::from(Span::styled(
                    "[y] restart   [n/Esc] cancel".to_string(),
                    Style::default().fg(hex_to_color(&state.config.theme.color_accent)),
                )),
            ];
            draw_text_popup(frame, area, " Restart Research ", lines);
        }

        // Join confirmation popup
        if let Some(ref popup) = state.join_confirm_popup {
            let repo = popup.repo_root.display().to_string();
            let workspace = popup.workspace_root.display().to_string();
            let lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    format!("Join {repo}"),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from(format!("into the workspace {workspace}?")),
                Line::from(String::new()),
                Line::from(format!(
                    "Its {} task(s) move to the workspace board. From then on,",
                    popup.task_count
                )),
                Line::from("opening the repository opens the workspace instead.".to_string()),
                Line::from("Its own board is kept but no longer used. One-way.".to_string()),
                Line::from(String::new()),
                Line::from(Span::styled(
                    "[y] join   [n/Esc] cancel".to_string(),
                    Style::default().fg(hex_to_color(&state.config.theme.color_accent)),
                )),
            ];
            let widest = lines.iter().map(|l| l.width()).max().unwrap_or(60);
            let width = (widest as u16 + 6).min(area.width.saturating_sub(4));
            let height = (lines.len() as u16 + 4).min(area.height.saturating_sub(2));
            let popup_area = Rect {
                x: area.x + area.width.saturating_sub(width) / 2,
                y: area.y + area.height.saturating_sub(height) / 2,
                width,
                height,
            };
            frame.render_widget(Clear, popup_area);
            frame.render_widget(
                Block::default()
                    .title(" Join Workspace ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow)),
                popup_area,
            );
            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 1,
            });
            frame.render_widget(
                Paragraph::new(lines)
                    .style(Style::default().fg(Color::White))
                    .wrap(Wrap { trim: false }),
                inner,
            );
        }

        if let Some(ref popup) = state.repo_remove_popup {
            let accent = hex_to_color(&state.config.theme.color_accent);
            let mut lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    format!("Remove `{}` from this workspace's board?", popup.rel),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from(String::new()),
            ];
            if popup.materialises {
                lines.push(Line::from(
                    "This writes the discovered list to `repos` in .agtx/config.toml:".to_string(),
                ));
                lines.push(Line::from(
                    "new child repositories no longer appear on their own.".to_string(),
                ));
            }
            if popup.done_count > 0 {
                lines.push(Line::from(format!(
                    "Its {} Done task(s) stay in the database.",
                    popup.done_count
                )));
            }
            lines.push(Line::from(
                "Nothing on disk is deleted — `a` adds it back.".to_string(),
            ));
            lines.push(Line::from(String::new()));
            lines.push(Line::from(Span::styled(
                "[y] remove   [n/Esc] cancel".to_string(),
                Style::default().fg(accent),
            )));
            draw_text_popup(frame, area, " Remove Repository ", lines);
        }

        if let Some(ref popup) = state.repo_add_popup {
            let accent = hex_to_color(&state.config.theme.color_accent);
            let dimmed = hex_to_color(&state.config.theme.color_dimmed);
            let mut lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    "Add a repository to this workspace's board".to_string(),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from(Span::styled(
                    format!("in {}", popup.workspace_root.display()),
                    Style::default().fg(dimmed),
                )),
                Line::from(String::new()),
            ];
            if popup.repos.is_empty() {
                lines.push(Line::from(if popup.auto_discovery {
                    "`repos` is unset — every child repository is already on the board.".to_string()
                } else {
                    "No child repository is missing from the board.".to_string()
                }));
            }
            for (i, rel) in popup.repos.iter().enumerate() {
                lines.push(if i == popup.selected {
                    Line::from(Span::styled(
                        format!("> {rel}"),
                        Style::default()
                            .fg(hex_to_color(&state.config.theme.color_selected))
                            .bold(),
                    ))
                } else {
                    Line::from(format!("  {rel}"))
                });
            }
            if !popup.other_dirs.is_empty() {
                lines.push(Line::from(String::new()));
                lines.push(Line::from(Span::styled(
                    "Not git repositories (run `git init` there to add):".to_string(),
                    Style::default().fg(dimmed),
                )));
                for rel in popup.other_dirs.iter().take(REPO_ADD_OTHER_DIRS_SHOWN) {
                    lines.push(Line::from(Span::styled(
                        format!("  {rel}"),
                        Style::default().fg(dimmed),
                    )));
                }
                let more = popup
                    .other_dirs
                    .len()
                    .saturating_sub(REPO_ADD_OTHER_DIRS_SHOWN);
                if more > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("  …and {more} more"),
                        Style::default().fg(dimmed),
                    )));
                }
            }
            lines.push(Line::from(String::new()));
            lines.push(Line::from(Span::styled(
                if popup.repos.is_empty() {
                    "[Esc] close".to_string()
                } else {
                    "[Enter] add   [j/k] move   [Esc] cancel".to_string()
                },
                Style::default().fg(accent),
            )));
            draw_text_popup(frame, area, " Add Repository ", lines);
        }

        // Trust confirmation popup
        if let Some(ref popup) = state.trust_confirm_popup {
            // Sized to the content. At a fixed 30% height the answer line fell
            // off the bottom as soon as a project declared two fields — a
            // consent dialog that hides how to answer it.
            let path = popup.project_path.display().to_string();
            let widest = popup
                .dangerous
                .iter()
                .map(|(f, v)| f.len() + v.chars().count() + 5)
                .chain(std::iter::once(path.chars().count()))
                .max()
                .unwrap_or(60)
                .max(52);
            let width = (widest as u16 + 6).min(area.width.saturating_sub(4));
            // path + intro + blank + heading + fields + blank + answer, then
            // borders and the vertical margin.
            let rows = 4 + popup.dangerous.len().max(1) as u16 + 2;
            let height = (rows + 4).min(area.height.saturating_sub(2));
            let popup_area = Rect {
                x: area.x + area.width.saturating_sub(width) / 2,
                y: area.y + area.height.saturating_sub(height) / 2,
                width,
                height,
            };
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Untrusted Project Config ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow));
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 1,
            });
            // Left-aligned, and showing the actual values: this is a consent
            // dialog, and a centred summary of "dangerous fields" tells the
            // user nothing about what would run.
            let mut lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    format!("{}", popup.project_path.display()),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from(Span::styled(
                    "ships an .agtx/config.toml agtx has not seen before.".to_string(),
                    Style::default().fg(Color::White),
                )),
                Line::from(String::new()),
            ];
            if popup.dangerous.is_empty() {
                lines.push(Line::from(Span::styled(
                    "It declares no scripts or file copies.".to_string(),
                    Style::default().fg(Color::White),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "Trusting it lets agtx run:".to_string(),
                    Style::default().fg(Color::White),
                )));
                for (field, value) in &popup.dangerous {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {field} = "),
                            Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
                        ),
                        Span::styled(value.clone(), Style::default().fg(Color::Yellow)),
                    ]));
                }
            }
            lines.push(Line::from(String::new()));
            lines.push(Line::from(Span::styled(
                "[y] trust and enable    [n] leave disabled".to_string(),
                Style::default().fg(hex_to_color(&state.config.theme.color_selected)),
            )));

            let content = Paragraph::new(Text::from(lines))
                .style(Style::default().fg(Color::White))
                .wrap(Wrap { trim: false });
            frame.render_widget(content, inner);
        }

        // Update popup ([u])
        if let Some(ref popup) = state.update_popup {
            draw_update_popup(state, popup, frame, area);
        }

        // Plugin selection popup
        if let Some(ref popup) = state.plugin_select_popup {
            let popup_area = centered_rect(50, 40, area);
            frame.render_widget(Clear, popup_area);

            let main_block = Block::default()
                .title(" Select Workflow Plugin ")
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)),
                );
            frame.render_widget(main_block, popup_area);

            let inner = popup_area.inner(ratatui::layout::Margin {
                horizontal: 2,
                vertical: 1,
            });
            let mut lines: Vec<Line> = Vec::new();

            for (i, opt) in popup.options.iter().enumerate() {
                let is_selected = i == popup.selected;
                let marker = if is_selected { "> " } else { "  " };
                let check = if opt.active { " ✓" } else { "" };

                let name_style = if is_selected {
                    Style::default()
                        .fg(hex_to_color(&state.config.theme.color_selected))
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(hex_to_color(&state.config.theme.color_text))
                };

                lines.push(Line::from(vec![
                    Span::styled(marker, name_style),
                    Span::styled(&opt.label, name_style),
                    Span::styled(check, Style::default().fg(Color::Green)),
                ]));

                let desc_style =
                    Style::default().fg(hex_to_color(&state.config.theme.color_description));
                lines.push(Line::from(Span::styled(
                    format!("  {}", opt.description),
                    desc_style,
                )));
                lines.push(Line::from(""));
            }

            lines.push(Line::from(Span::styled(
                "  [Enter] select  [Esc] cancel",
                Style::default().fg(hex_to_color(&state.config.theme.color_dimmed)),
            )));

            let content = Paragraph::new(lines);
            frame.render_widget(content, inner);
        }

        // The `?` overlay
        if let Some(scroll) = state.help_scroll {
            draw_help(state, scroll, frame, area);
        }

        // The config editor
        if let Some(ref editor) = state.config_editor {
            draw_config_editor(state, editor, frame, area);
        }

        // Git diff / history popup
        if let Some(ref popup) = state.diff_popup {
            Self::draw_diff_popup(state, popup, frame, area);
        }

        if let Some(ref browser) = state.file_browser {
            draw_file_browser(state, browser, frame, area);
        }

        // Dependency-graph overlay
        if let Some(ref popup) = state.dep_graph_popup {
            Self::draw_dependency_graph(popup, frame, area, &state.config.theme);
        }

        // Repo-sync overlay
        if let Some(popup) = state.sync_popup.as_ref().filter(|p| p.visible) {
            Self::draw_sync_popup(popup, frame, area, &state.config.theme);
        }

        // Mobile overlay
        if let Some(ref popup) = state.mobile_popup {
            Self::draw_mobile_popup(
                popup,
                state.serve_session.as_ref(),
                frame,
                area,
                &state.config.theme,
            );
        }
    }

    /// Render the dependency-graph overlay: topological columns of task cards,
    /// with unblocked Backlog tasks in green and marked tasks reversed.
    fn draw_dependency_graph(
        popup: &DepGraphPopup,
        frame: &mut Frame,
        area: Rect,
        theme: &ThemeConfig,
    ) {
        let popup_area = centered_rect(90, 90, area);
        frame.render_widget(Clear, popup_area);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Title bar
                Constraint::Min(0),    // Columns
                Constraint::Length(1), // Footer
            ])
            .split(popup_area);

        // Title bar.
        let unblocked_count = popup.graph.nodes.iter().filter(|n| n.unblocked).count();
        let title = format!(
            " Dependency Graph — {} tasks, {} unblocked ",
            popup.graph.nodes.len(),
            unblocked_count
        );
        let title_bar = Paragraph::new(title).style(
            Style::default()
                .fg(Color::Black)
                .bg(hex_to_color(&theme.color_popup_header)),
        );
        frame.render_widget(title_bar, chunks[0]);

        let body = chunks[1];
        let level_count = popup.graph.level_count();
        if level_count == 0 {
            let empty = Paragraph::new("No tasks").block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(hex_to_color(&theme.color_popup_border))),
            );
            frame.render_widget(empty, body);
        } else {
            // Fit as many columns as possible at a fixed minimum width, starting
            // from the horizontal scroll offset.
            const COL_WIDTH: u16 = 26;
            let max_visible = (body.width / COL_WIDTH).max(1) as usize;
            // Record the viewport width so the key handler can keep the cursor in
            // view when scrolling horizontally.
            popup.visible_levels.set(max_visible);
            // Honor the stored offset, but always keep the selected node's level
            // on screen — covers the initial open (cursor may start in a far
            // level) and every navigation (the key handler just moves the cursor
            // and lets this clamp re-scroll).
            let sel_level = popup.graph.nodes.get(popup.selected).map_or(0, |n| n.level);
            let start = clamp_scroll_to_selected(
                popup.scroll_levels.get(),
                sel_level,
                max_visible,
                level_count,
            );
            // Persist the corrected offset so the footer hint stays in sync.
            popup.scroll_levels.set(start);
            let visible_cols = max_visible.min(level_count - start);
            let end = (start + visible_cols).min(level_count);

            let col_constraints: Vec<Constraint> = (start..end)
                .map(|_| Constraint::Ratio(1, (end - start) as u32))
                .collect();
            let col_areas = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(col_constraints)
                .split(body);

            for (slot, level) in (start..end).enumerate() {
                let col_area = col_areas[slot];
                Self::draw_dep_level_column(popup, frame, col_area, level, theme);
            }
        }

        // Footer.
        let scroll_hint = if level_count > 0 {
            let scroll = popup.scroll_levels.get();
            let first = scroll + 1;
            let last = (scroll + popup.visible_levels.get()).min(level_count);
            format!(" cols {first}-{last}/{level_count} ")
        } else {
            String::new()
        };
        let footer_text = format!(
            " [hjkl] move  [Space] mark  [a] all unblocked  [c] clear  [Enter] move {} →research  [q] close {}",
            popup.marked.len(),
            scroll_hint
        );
        let footer = Paragraph::new(footer_text).style(
            Style::default()
                .fg(Color::Black)
                .bg(hex_to_color(&theme.color_dimmed)),
        );
        frame.render_widget(footer, chunks[2]);
    }

    /// Render a single topological column (level) of the dependency graph.
    fn draw_dep_level_column(
        popup: &DepGraphPopup,
        frame: &mut Frame,
        area: Rect,
        level: usize,
        theme: &ThemeConfig,
    ) {
        let Some(indices) = popup.graph.levels.get(level) else {
            return;
        };

        // Column header.
        let header = Paragraph::new(format!("Level {level}"))
            .style(
                Style::default()
                    .fg(hex_to_color(&theme.color_column_header))
                    .bold(),
            )
            .alignment(Alignment::Center);
        let header_area = Rect { height: 1, ..area };
        frame.render_widget(header, header_area);

        // Each card is 4 rows tall (border + title + status + hint).
        const CARD_HEIGHT: u16 = 4;
        let mut y = area.y + 1;
        for &idx in indices {
            if y + CARD_HEIGHT > area.y + area.height {
                break;
            }
            let Some(node) = popup.graph.nodes.get(idx) else {
                continue;
            };
            let card_area = Rect {
                x: area.x,
                y,
                width: area.width,
                height: CARD_HEIGHT,
            };
            let is_cursor = idx == popup.selected;
            let is_marked = popup.marked.contains(&node.task_id);

            // Choose the node color by status / unblocked state.
            let base_color = if node.unblocked {
                Color::Green
            } else if matches!(node.status, TaskStatus::Done) {
                hex_to_color(&theme.color_dimmed)
            } else if matches!(node.status, TaskStatus::Backlog) {
                // Blocked Backlog (deps not satisfied).
                hex_to_color(&theme.color_dimmed)
            } else {
                hex_to_color(&theme.color_normal)
            };

            let border_style = if is_cursor {
                Style::default().fg(hex_to_color(&theme.color_selected))
            } else {
                Style::default().fg(base_color)
            };
            let border_type = if is_cursor {
                BorderType::Thick
            } else {
                BorderType::Plain
            };

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .border_type(border_type);
            let inner = block.inner(card_area);
            frame.render_widget(block, card_area);

            // Marker glyph: ✓ done, ⊘ blocked Backlog, ● unblocked, else space.
            let marker = if node.unblocked {
                "\u{25cf} " // ●
            } else if matches!(node.status, TaskStatus::Done) {
                "\u{2713} " // ✓
            } else if matches!(node.status, TaskStatus::Backlog) {
                "\u{2298} " // ⊘ blocked
            } else {
                "  "
            };

            let mut title_style = Style::default().fg(base_color);
            if is_marked {
                title_style = title_style.add_modifier(Modifier::REVERSED).bold();
            } else if is_cursor {
                title_style = title_style.bold();
            }

            // Title line (marker + truncated title).
            let title_text = truncate_str(&node.title, inner.width.saturating_sub(2) as usize);
            let title_line = Line::from(vec![
                Span::styled(marker, title_style),
                Span::styled(title_text, title_style),
            ]);
            // Status line: status, priority badge, then what this task holds
            // up (`→ dependents`).
            let mut status_text = format!("[{}]", node.status.as_str());
            if let Some(badge) = node.priority.badge() {
                status_text.push(' ');
                status_text.push_str(badge);
            }
            if !node.dependent_titles.is_empty() {
                status_text.push_str(" \u{2192} ");
                status_text.push_str(&node.dependent_titles.join(", "));
            }
            let status_line = Line::from(Span::styled(
                truncate_str(&status_text, inner.width as usize),
                Style::default().fg(hex_to_color(&theme.color_description)),
            ));
            // Dependency hint line.
            let hint = if node.dep_titles.is_empty() {
                String::new()
            } else {
                let joined = node.dep_titles.join(", ");
                format!(
                    "\u{2190} {}",
                    truncate_str(&joined, inner.width.saturating_sub(2) as usize)
                )
            };
            let hint_line = Line::from(Span::styled(
                hint,
                Style::default().fg(hex_to_color(&theme.color_dimmed)),
            ));

            let para = Paragraph::new(vec![title_line, status_line, hint_line]);
            frame.render_widget(para, inner);

            y += CARD_HEIGHT;
        }
    }

    fn draw_shell_popup(popup: &ShellPopup, frame: &mut Frame, area: Rect, theme: &ThemeConfig) {
        let popup_area = if popup.fullscreen {
            area
        } else {
            centered_rect_fixed_width(SHELL_POPUP_WIDTH, SHELL_POPUP_HEIGHT_PERCENT, area)
        };

        // Parse ANSI escape sequences for colors
        // Parsed by the watcher, and borrowed rather than cloned: only the rows
        // that fit on screen are copied, not the whole cached pane.
        let styled_lines = popup.cached_lines.as_slice();

        // Build colors from theme
        let colors = shell_popup::ShellPopupColors {
            border: hex_to_color(&theme.color_popup_border),
            header_fg: Color::Black,
            header_bg: hex_to_color(&theme.color_popup_header),
            footer_fg: Color::Black,
            footer_bg: hex_to_color(&theme.color_dimmed),
            escalation_fg: Color::Black,
            escalation_bg: Color::Yellow,
        };

        shell_popup::render_shell_popup(popup, frame, popup_area, styled_lines, &colors);
    }

    /// A column's title and rule: the top two rows of a column.
    fn draw_column_header(
        frame: &mut Frame,
        styles: TuiStyles,
        column_area: Rect,
        status: TaskStatus,
        count: usize,
        breakdown: Vec<Span<'static>>,
        is_selected_column: bool,
    ) {
            let title_style = if is_selected_column {
                Style::default().fg(styles.selected).bold()
            } else {
                Style::default().fg(styles.column_header).bold()
            };

            let header_area = Rect {
                height: 2,
                ..column_area
            };
            let title = Span::styled(
                format!(" {}", status.display_name().to_uppercase()),
                title_style,
            );
            let count = Span::styled(format!("  {}", count), styles.muted());
            let mut spans = vec![title, count];
            // The per-status breakdown goes whole or not at all: a half-cut
            // `▶3 ?` would misreport a count.
            if !breakdown.is_empty()
                && spans_width(&spans) + 2 + spans_width(&breakdown)
                    <= column_area.width as usize
            {
                spans.push(Span::raw("  "));
                spans.extend(breakdown);
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect {
                    height: 1,
                    ..header_area
                },
            );
            let rule_color = if is_selected_column {
                styles.selected
            } else {
                styles.dimmed
            };
            frame.render_widget(
                Paragraph::new("─".repeat(header_area.width as usize))
                    .style(Style::default().fg(rule_color)),
                Rect {
                    y: header_area.y + 1,
                    height: 1,
                    ..header_area
                },
            );

    }

    /// The board with epic lanes: column headers once across the top, then one
    /// band per lane — a header line naming the epic, and its children's cards
    /// in the columns below it. The stack scrolls by whole rows of cards to keep
    /// the cursor in view (`lane_scroll`); when the top of the view falls inside
    /// a lane's cards, that lane's header is pinned to the top row. A card that
    /// would be clipped at the bottom is not drawn.
    fn draw_lanes(
        state: &AppState,
        frame: &mut Frame,
        area: Rect,
        board_areas: &[Rect],
        visible_range: std::ops::Range<usize>,
    ) {
        let styles = TuiStyles::from_theme(&state.config.theme);
        let board = &state.board;
        let statuses = TaskStatus::columns();

        for (slot, i) in visible_range.clone().enumerate() {
            let column = board.visible_in_column(i);
            Self::draw_column_header(
                frame,
                styles,
                board_areas[slot * 2],
                statuses[i],
                column.len(),
                phase_count_spans(
                    &PhaseCounts::tally(column.iter().copied(), &state.phase_status_cache),
                    &state.config.theme,
                ),
                board.selected_column == i,
            );
        }

        let viewport = Rect {
            y: area.y + 2,
            height: area.height.saturating_sub(2),
            ..area
        };
        let card_height = card_height_for_width(board_areas[0].width) as i64;
        let roles = Self::selected_dep_roles(state);

        // Lay every lane out top to bottom: (lane, top, open, body height), and
        // the rows the stack may start at.
        let lanes = board.lanes();
        let mut layout: Vec<(&super::board::Lane, i64, bool, i64)> = Vec::new();
        let mut stops: Vec<LaneStop> = Vec::new();
        let mut y: i64 = 0;
        for (index, lane) in lanes.iter().enumerate() {
            let open = lane
                .epic_id
                .as_ref()
                .is_none_or(|id| !board.collapsed.contains(id));
            let most = (0..statuses.len())
                .map(|c| board.tasks_in_cell(lane.epic_id.as_deref(), c).len())
                .max()
                .unwrap_or(0) as i64;
            let body = match (open, most) {
                (false, _) => 0,
                (true, 0) => 1,
                (true, n) => n * card_height,
            };
            stops.push(LaneStop {
                row: y,
                lane: index,
                is_header: true,
            });
            if open {
                for k in 0..most.max(1) {
                    stops.push(LaneStop {
                        row: y + 1 + k * card_height,
                        lane: index,
                        is_header: false,
                    });
                }
            }
            layout.push((lane, y, open, body));
            y += 1 + body;
        }

        // The cursor's extent, so the scroll keeps it on screen.
        let (sel_top, sel_height) = layout
            .iter()
            .find(|(lane, ..)| lane.epic_id == board.selected_lane)
            .map(|&(_, top, open, body)| {
                let cell = board.tasks_in_column(board.selected_column).len();
                if board.header_focused || !open || cell == 0 {
                    (top, 1 + body.min(card_height))
                } else {
                    (top + 1 + board.selected_row as i64 * card_height, card_height)
                }
            })
            .unwrap_or((0, 1));
        let view_h = viewport.height as i64;
        let (offset, pinned) = lane_scroll(&stops, sel_top, sel_height, view_h);
        // Stack rows are drawn from this viewport row down; row 0 holds the
        // pinned header, if any.
        let content_y0: i64 = if pinned.is_some() { 1 } else { 0 };
        let header_rect = |y: i64| Rect {
            y: viewport.y + y as u16,
            height: 1,
            ..viewport
        };

        for &(lane, top, open, body) in &layout {
            let header_y = top - offset + content_y0;
            if (content_y0..view_h).contains(&header_y) {
                let selected = board.header_focused && lane.epic_id == board.selected_lane;
                frame.render_widget(
                    Paragraph::new(Self::lane_header_line(
                        board,
                        &state.phase_status_cache,
                        lane,
                        open,
                        selected,
                        styles,
                        viewport.width,
                    )),
                    header_rect(header_y),
                );
            }
            if !open {
                continue;
            }

            let body_top = top + 1;
            let mut any = false;
            for (slot, i) in visible_range.clone().enumerate() {
                let column_area = board_areas[slot * 2];
                let cell = board.tasks_in_cell(lane.epic_id.as_deref(), i);
                any |= !cell.is_empty();
                for (j, task) in cell.iter().enumerate() {
                    let card_y = body_top + j as i64 * card_height - offset + content_y0;
                    if card_y < content_y0 {
                        continue;
                    }
                    let room = view_h - card_y;
                    if room < 3 {
                        break;
                    }
                    let card_area = Rect {
                        x: column_area.x,
                        y: viewport.y + card_y as u16,
                        width: column_area.width,
                        height: card_height.min(room) as u16,
                    };
                    let is_selected = !board.header_focused
                        && lane.epic_id == board.selected_lane
                        && board.selected_column == i
                        && board.selected_row == j;
                    Self::draw_task_card(
                        frame,
                        task,
                        card_area,
                        is_selected,
                        &state.config.theme,
                        state.phase_status_cache.get(&task.id),
                        Self::card_deps(state, task, &roles),
                        state.workspace.is_some() && state.repo_filter.is_none(),
                    );
                }
            }
            let empty_y = body_top - offset + content_y0;
            if !any && body > 0 && (content_y0..view_h).contains(&empty_y) {
                frame.render_widget(
                    Paragraph::new("  No tasks · [o] new").style(styles.muted()),
                    header_rect(empty_y),
                );
            }
        }

        if let Some(&(lane, _, open, _)) = pinned.and_then(|index| layout.get(index)) {
            let selected = board.header_focused && lane.epic_id == board.selected_lane;
            frame.render_widget(
                Paragraph::new(Self::lane_header_line(
                    board,
                    &state.phase_status_cache,
                    lane,
                    open,
                    selected,
                    styles,
                    viewport.width,
                )),
                header_rect(0),
            );
        }
    }

    /// A lane's header line: the epic's title and progress (or ` no epic` for
    /// the default lane), then a rule to the edge of `width`.
    fn lane_header_line(
        board: &BoardState,
        phase_status_cache: &HashMap<String, (PhaseStatus, Instant)>,
        lane: &super::board::Lane,
        open: bool,
        selected: bool,
        styles: TuiStyles,
        width: u16,
    ) -> Line<'static> {
        let style = if selected {
            Style::default().fg(styles.selected).bold()
        } else {
            Style::default().fg(styles.column_header).bold()
        };
        let label = match lane.epic_id.as_deref() {
            Some(id) => {
                let epic = board.tasks.iter().find(|t| t.id == id);
                let children: Vec<&Task> = board
                    .tasks
                    .iter()
                    .filter(|t| t.parent_id.as_deref() == Some(id))
                    .collect();
                let progress = crate::db::EpicProgress::of(&children);
                // The epic is a header, not a card, so its research or
                // split session's phase status is drawn here; before the
                // first poll lands, only that a session exists is known.
                let session = epic.is_some_and(|e| e.session_name.is_some());
                let suffix = match phase_status_cache.get(id) {
                    Some((status, _)) => format!("  \u{00b7} {}", phase_label(*status)),
                    None if session => "  \u{00b7} session open".to_string(),
                    None => String::new(),
                };
                format!(
                    " {} \u{25c6} {}  {}/{} done{}",
                    if open { "\u{25be}" } else { "\u{25b8}" },
                    epic.map_or("", |e| e.title.as_str()),
                    progress.done,
                    progress.total,
                    suffix,
                )
            }
            None => " no epic".to_string(),
        };
        let used = Span::raw(label.as_str()).width() + 1;
        let rule = "\u{2500}".repeat((width as usize).saturating_sub(used));
        Line::from(vec![
            Span::styled(label, style),
            Span::raw(" "),
            Span::styled(rule, styles.muted()),
        ])
    }

    /// The selected task's dependencies and dependents on the board, for the
    /// cards' highlight. Empty when nothing (or a lane header with no
    /// dependency edges) is selected.
    fn selected_dep_roles(state: &AppState) -> HashMap<String, crate::tui::dep_graph::DepRole> {
        state
            .board
            .selected_task()
            .map(|sel| {
                crate::tui::dep_graph::dep_roles(sel, &state.board.tasks)
                    .into_iter()
                    .map(|(id, role)| (id.to_string(), role))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One card's dependency rendering: lock, markers and highlight.
    fn card_deps(
        state: &AppState,
        task: &Task,
        roles: &HashMap<String, crate::tui::dep_graph::DepRole>,
    ) -> CardDeps {
        let counts = state.dep_counts.get(&task.id).copied().unwrap_or_default();
        CardDeps {
            blocked: state
                .deps_satisfied_cache
                .get(&task.id)
                .is_some_and(|satisfied| !satisfied),
            waits_on: counts.waits_on,
            blocks: counts.blocks,
            highlight: roles.get(&task.id).copied(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_task_card(
        frame: &mut Frame,
        task: &Task,
        area: Rect,
        is_selected: bool,
        theme: &ThemeConfig,
        phase_status: Option<&(PhaseStatus, Instant)>,
        deps: CardDeps,
        show_repo: bool,
    ) {
        use crate::tui::dep_graph::DepRole;
        let styles = TuiStyles::from_theme(theme);
        // A card related to the selected one is outlined: its dependencies in
        // the accent colour, its dependents in the column-header colour.
        let border_style = if is_selected {
            Style::default().fg(styles.selected)
        } else {
            match deps.highlight {
                Some(DepRole::Dependency) => Style::default().fg(hex_to_color(&theme.color_accent)),
                Some(DepRole::Dependent) => {
                    Style::default().fg(hex_to_color(&theme.color_column_header))
                }
                None => Style::default().fg(styles.dimmed),
            }
        };

        let title_style = if is_selected {
            Style::default()
                .fg(hex_to_color(&theme.color_selected))
                .bold()
        } else {
            Style::default().fg(hex_to_color(&theme.color_text)).bold()
        };

        let card_block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .border_type(if is_selected {
                BorderType::Rounded
            } else {
                BorderType::Plain
            });
        let block_inner = card_block.inner(area);
        frame.render_widget(card_block, area);
        let inner = Rect {
            x: block_inner.x.saturating_add(1),
            width: block_inner.width.saturating_sub(2),
            ..block_inner
        };

        // Title line: priority badge, then the phase indicator (or the
        // dependency lock), then the title.
        let mut prefix: Vec<Span> = Vec::new();
        if let Some(badge) = task.priority.badge() {
            let style = match task.priority {
                crate::db::TaskPriority::Urgent => Style::default().fg(Color::Red).bold(),
                crate::db::TaskPriority::High => {
                    Style::default().fg(hex_to_color(&theme.color_accent)).bold()
                }
                crate::db::TaskPriority::Medium => {
                    Style::default().fg(hex_to_color(&theme.color_text))
                }
                _ => Style::default().fg(hex_to_color(&theme.color_dimmed)),
            };
            prefix.push(Span::styled(format!("{badge} "), style));
        }

        if shows_phase_indicator(task) {
            let indicator = match phase_status {
                Some((status, _)) => {
                    let (glyph, style) = phase_glyph(*status, theme);
                    Span::styled(format!("{glyph} "), style)
                }
                None => Span::raw(""),
            };
            prefix.push(indicator);
            // Escalation warning indicator
            if task.escalation_note.is_some() {
                prefix.push(Span::styled(
                    "\u{26a0} ",
                    Style::default()
                        .fg(hex_to_color(&theme.color_accent))
                        .bold(),
                ));
            }
        } else if deps.blocked {
            prefix.push(Span::styled(
                "\u{2298} ",
                Style::default().fg(hex_to_color(&theme.color_dimmed)),
            ));
        }

        // An epic not yet heading a lane is a card; the badge says what it is.
        let full_title = if task.is_epic() {
            format!("\u{25c6} {}", task.title)
        } else {
            task.title.clone()
        };
        // Truncate title to fit (char-safe for UTF-8)
        let max_title_len = (inner.width as usize).saturating_sub(1);
        let title: String = if full_title.chars().count() > max_title_len {
            let truncated: String = full_title
                .chars()
                .take(max_title_len.saturating_sub(3))
                .collect();
            format!("{}...", truncated)
        } else {
            full_title
        };
        prefix.push(Span::styled(title, title_style));
        frame.render_widget(
            Paragraph::new(Line::from(prefix)),
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: 1,
            },
        );

        // Footer line: dependency markers, a compact phase label, the repo and
        // the agent badge. A Backlog card without a session gets one only for
        // its markers.
        let show_agent = task.status != TaskStatus::Backlog || task.session_name.is_some();
        let has_markers = deps.waits_on > 0 || deps.blocks > 0 || deps.highlight.is_some();
        let footer_height = if (show_agent || has_markers) && inner.height > 2 {
            1u16
        } else {
            0u16
        };

        // Preview area (below title) - always show description
        if inner.height > 1 + footer_height {
            let preview_area = Rect {
                x: inner.x,
                y: inner.y + 1,
                width: inner.width,
                height: inner.height.saturating_sub(1 + footer_height),
            };

            // Show description or placeholder
            let preview_text = task.description.as_deref().unwrap_or("");

            // Truncate description to fit preview area
            let max_chars = (preview_area.width as usize) * (preview_area.height as usize);
            let truncated: String = if preview_text.chars().count() > max_chars {
                format!(
                    "{}...",
                    preview_text
                        .chars()
                        .take(max_chars.saturating_sub(3))
                        .collect::<String>()
                )
            } else {
                preview_text.to_string()
            };

            let preview = Paragraph::new(truncated)
                .style(Style::default().fg(styles.description))
                .wrap(Wrap { trim: true });
            frame.render_widget(preview, preview_area);
        }

        // Agent footer
        if footer_height > 0 {
            let footer_area = Rect {
                x: inner.x,
                y: inner.y + inner.height.saturating_sub(1),
                width: inner.width,
                height: 1,
            };
            // Pure white stays `Color::White` rather than becoming truecolor: it
            // is an ANSI palette entry, which a themed terminal renders as its
            // own white. Rgb(255,255,255) would override the user's theme.
            let to_color = |(r, g, b): (u8, u8, u8)| {
                if (r, g, b) == (255, 255, 255) {
                    Color::White
                } else {
                    Color::Rgb(r, g, b)
                }
            };
            let agent_style = match agent::spec(task.agent.as_str()) {
                Some(spec) => {
                    let style = Style::default().fg(to_color(spec.label_fg));
                    match spec.label_bg {
                        Some(bg) => style.bg(to_color(bg)),
                        None => style,
                    }
                }
                None => Style::default().fg(Color::White),
            };
            let phase_label = phase_status.map(|(status, _)| phase_label(*status));
            let mut markers = Vec::new();
            // Relation to the selected card first, then the counts.
            match deps.highlight {
                Some(DepRole::Dependency) => markers.push(Span::styled(
                    "\u{21e0}dep ",
                    Style::default().fg(hex_to_color(&theme.color_accent)).bold(),
                )),
                Some(DepRole::Dependent) => markers.push(Span::styled(
                    "\u{21e2}waits ",
                    Style::default()
                        .fg(hex_to_color(&theme.color_column_header))
                        .bold(),
                )),
                None => {}
            }
            if deps.waits_on > 0 {
                markers.push(Span::styled(
                    format!("\u{29d6}{} ", deps.waits_on),
                    styles.muted(),
                ));
            }
            if deps.blocks > 0 {
                markers.push(Span::styled(
                    format!("\u{21e2}{} ", deps.blocks),
                    Style::default().fg(hex_to_color(&theme.color_accent)),
                ));
            }
            let mut spans = Vec::new();
            if let Some(label) = phase_label {
                spans.push(Span::styled(label, styles.muted()));
            }
            // On a workspace board, the repository the task runs in — dimmed,
            // before the agent. Not when the board is already narrowed to it.
            if show_repo {
                let repo = match task.repo_path.as_deref() {
                    Some(rel) => rel.rsplit('/').next().unwrap_or(rel).to_string(),
                    None if task.is_epic() => "workspace".to_string(),
                    None => "no repo".to_string(),
                };
                let sep = if spans.is_empty() { "" } else { "  " };
                spans.push(Span::styled(format!("{sep}{repo}"), styles.muted()));
            }
            // Markers go first, but give way to the phase label, repo and agent
            // on a narrow card rather than pushing the agent badge off it.
            let agent_width = if show_agent { task.agent.chars().count() + 2 } else { 0 };
            // The profile (account) the session runs under, dimmed before the
            // agent — first to go on a narrow card.
            if show_agent {
                if let Some(profile) = task.profile.as_deref() {
                    let sep = if spans.is_empty() { "" } else { "  " };
                    let span = Span::styled(format!("{sep}@{profile}"), styles.muted());
                    let rest: usize = spans.iter().map(|span| span.width()).sum();
                    if rest + span.width() + agent_width < footer_area.width as usize {
                        spans.push(span);
                    }
                }
            }
            let rest: usize = spans.iter().map(|span| span.width()).sum();
            let marker_width: usize = markers.iter().map(|span| span.width()).sum();
            if rest + marker_width + agent_width <= footer_area.width as usize {
                markers.append(&mut spans);
                spans = markers;
            }
            if show_agent {
                let used: usize = spans.iter().map(|span| span.width()).sum();
                let agent = format!(" {} ", task.agent);
                let gap =
                    (footer_area.width as usize).saturating_sub(used + agent.chars().count());
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(agent, agent_style));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)), footer_area);
        }
    }

    fn draw_sidebar(state: &AppState, frame: &mut Frame, area: Rect) {
        let styles = TuiStyles::from_theme(&state.config.theme);
        // Show projects from database
        let current_path = state
            .project_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());

        let items: Vec<ListItem> = state
            .projects
            .iter()
            .enumerate()
            .map(|(i, project)| {
                let is_selected = i == state.selected_project && state.sidebar_focused;
                let repos = repo_count(&state.sidebar_all, &project.path);
                let expanded = workspace_expanded(
                    &project.path,
                    state.sidebar_anchor.as_deref(),
                    &state.sidebar_folds,
                );
                let same_board = current_path.as_ref() == Some(&project.path);
                // A board narrowed to a folded-away repository marks its header.
                let is_current = same_board
                    && (project.repo_filter() == state.repo_filter
                        || (project.kind == ProjectKind::Workspace
                            && state.repo_filter.is_some()
                            && !expanded
                            && repos > 0));

                let style = if is_selected {
                    Style::default()
                        .bg(hex_to_color(&state.config.theme.color_selected))
                        .fg(Color::Black)
                } else if is_current {
                    Style::default().fg(hex_to_color(&state.config.theme.color_selected))
                } else {
                    Style::default().fg(hex_to_color(&state.config.theme.color_text))
                };

                let marker = if is_current { "▌" } else { " " };
                let label = match project.kind {
                    ProjectKind::Workspace if repos > 0 && expanded => {
                        format!("\u{25be} {}", project.row_label())
                    }
                    ProjectKind::Workspace if repos > 0 => {
                        format!("\u{25b8} {} {}", project.row_label(), repos)
                    }
                    _ => project.row_label(),
                };
                ListItem::new(format!("{} {}", marker, label)).style(style)
            })
            .collect();

        let title_style = if state.sidebar_focused {
            Style::default().fg(styles.selected).bold()
        } else {
            Style::default().fg(styles.column_header).bold()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" PROJECTS", title_style),
                Span::styled(
                    format!(
                        "  {}",
                        state
                            .projects
                            .iter()
                            .filter(|p| !matches!(p.kind, ProjectKind::Repo(_)))
                            .count()
                    ),
                    styles.muted(),
                ),
            ])),
            Rect { height: 1, ..area },
        );
        frame.render_widget(
            Paragraph::new("─".repeat(area.width.saturating_sub(1) as usize)).style(styles.muted()),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
        let list_rect = Rect {
            x: area.x + 1,
            y: area.y + 3,
            width: area.width.saturating_sub(2),
            height: area.height.saturating_sub(3),
        };
        // Stateful so the list scrolls to keep the selection on screen; a
        // stateless `List` always draws from the first item.
        let mut list_state = Self::project_list_state(state);
        frame.render_stateful_widget(List::new(items), list_rect, &mut list_state);
        state.project_list_offset.set(list_state.offset());
        frame.render_widget(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(styles.muted()),
            area,
        );
        // Over the right border line, on the rows the list occupies.
        Self::draw_project_list_scrollbar(
            state,
            frame,
            Rect {
                y: list_rect.y,
                height: list_rect.height,
                ..area
            },
            list_rect.height,
        );
    }

    /// The project list's selection and the offset it was last drawn at.
    fn project_list_state(state: &AppState) -> ListState {
        let selected = (!state.projects.is_empty()).then_some(state.selected_project);
        ListState::default()
            .with_offset(state.project_list_offset.get())
            .with_selected(selected)
    }

    /// A scrollbar down `track`'s right column, only when the projects
    /// overflow the `rows` the list has.
    fn draw_project_list_scrollbar(state: &AppState, frame: &mut Frame, track: Rect, rows: u16) {
        if state.projects.len() <= rows as usize {
            return;
        }
        let mut scrollbar_state =
            ScrollbarState::new(state.projects.len()).position(state.selected_project);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .style(Style::default().fg(hex_to_color(&state.config.theme.color_dimmed))),
            track,
            &mut scrollbar_state,
        );
    }

    /// Draw the diff / history popup. Called from both the board and the
    /// dashboard, since `L` opens it from either project list.
    fn draw_diff_popup(state: &AppState, popup: &DiffPopup, frame: &mut Frame, area: Rect) {
        let popup_area = centered_rect(80, 80, area);
        frame.render_widget(Clear, popup_area);

        let popup_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Title bar
                Constraint::Min(0),    // Content
                Constraint::Length(1), // Footer
            ])
            .split(popup_area);

        let label = match popup.kind {
            TextPopupKind::Diff => "Diff",
            TextPopupKind::History => "History",
        };
        let title = format!(" {}: {} ", label, popup.title);
        let title_bar = Paragraph::new(title).style(
            Style::default()
                .fg(Color::Black)
                .bg(hex_to_color(&state.config.theme.color_popup_header)),
        );
        frame.render_widget(title_bar, popup_chunks[0]);

        let selected = hex_to_color(&state.config.theme.color_selected);
        let lines: Vec<Line> = popup
            .diff_content
            .lines()
            .skip(popup.scroll_offset)
            .take(popup_chunks[1].height.saturating_sub(2) as usize)
            .map(|line| match popup.kind {
                TextPopupKind::Diff => {
                    let style = if line.starts_with('+') && !line.starts_with("+++") {
                        Style::default().fg(Color::Green)
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        Style::default().fg(Color::Red)
                    } else if line.starts_with("@@") {
                        Style::default().fg(Color::Cyan)
                    } else if line.starts_with("diff ") || line.starts_with("index ") {
                        Style::default().fg(selected)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    Line::from(Span::styled(line, style))
                }
                TextPopupKind::History => Line::from(
                    history_line_parts(line)
                        .into_iter()
                        .map(|(part, text)| {
                            let style = match part {
                                HistoryPart::Hash => Style::default().fg(selected),
                                HistoryPart::Refs => Style::default().fg(Color::Cyan),
                                HistoryPart::Subject => Style::default().fg(Color::White),
                            };
                            Span::styled(text, style)
                        })
                        .collect::<Vec<_>>(),
                ),
            })
            .collect();

        let content =
            Paragraph::new(lines).block(Block::default().borders(Borders::ALL).border_style(
                Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)),
            ));
        frame.render_widget(content, popup_chunks[1]);

        let total_lines = popup.diff_content.lines().count();
        let footer_text = format!(
            " [j/k] scroll  [d/u] page  [g/G] top/bottom  [q/Esc] close  ({}/{}) ",
            popup.scroll_offset + 1,
            total_lines
        );
        let footer = Paragraph::new(footer_text).style(
            Style::default()
                .fg(Color::Black)
                .bg(hex_to_color(&state.config.theme.color_dimmed)),
        );
        frame.render_widget(footer, popup_chunks[2]);
    }

    fn draw_dashboard(state: &AppState, frame: &mut Frame, area: Rect) {
        let dimmed_color = hex_to_color(&state.config.theme.color_dimmed);
        let selected_color = hex_to_color(&state.config.theme.color_selected);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(10), // Logo + subtitle
                Constraint::Min(0),     // Project list or options
                Constraint::Length(3),  // Footer
            ])
            .split(area);

        // ASCII art logo — hardcoded gold to match docs/banner.svg
        let logo_color = Color::Rgb(234, 212, 154); // #ead49a
        let logo = vec![
            Line::from(""),
            Line::from(Span::styled(
                " █████╗  ██████╗████████╗██╗  ██╗",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(Span::styled(
                "██╔══██╗██╔════╝╚══██╔══╝╚██╗██╔╝",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(Span::styled(
                "███████║██║  ███╗  ██║    ╚███╔╝ ",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(Span::styled(
                "██╔══██║██║   ██║  ██║    ██╔██╗ ",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(Span::styled(
                "██║  ██║╚██████╔╝  ██║   ██╔╝ ██╗",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(Span::styled(
                "╚═╝  ╚═╝ ╚═════╝   ╚═╝   ╚═╝  ╚═╝",
                Style::default().fg(logo_color).bold(),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Autonomous multi-session spec-driven AI coding orchestration in the terminal",
                Style::default().fg(dimmed_color),
            )),
        ];
        // A user in dashboard mode is between projects, which is the best
        // moment there is to be told. The logo block has exactly one spare row.
        let mut logo = logo;
        if let Some(ref update) = state.update_available {
            logo.push(Line::from(vec![
                Span::styled(
                    format!("⬆ agtx {} available ", update.latest),
                    Style::default().fg(selected_color),
                ),
                Span::styled("[u]", Style::default().fg(dimmed_color)),
            ]));
        }
        let logo_widget = Paragraph::new(logo).alignment(Alignment::Center);
        frame.render_widget(logo_widget, chunks[0]);

        // Project list or options
        if state.show_project_list && !state.projects.is_empty() {
            let items: Vec<ListItem> = state
                .projects
                .iter()
                .enumerate()
                .map(|(i, project)| {
                    let is_selected = i == state.selected_project;
                    let style = if is_selected {
                        Style::default().bg(dimmed_color).fg(Color::White)
                    } else {
                        Style::default()
                    };
                    ListItem::new(format!("  {}", project.row_label())).style(style)
                })
                .collect();

            let list = List::new(items).block(
                Block::default()
                    .title(" Projects [j/k] navigate [Enter] open [L] log [Esc] back ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(selected_color)),
            );
            let mut list_state = Self::project_list_state(state);
            frame.render_stateful_widget(list, chunks[1], &mut list_state);
            state.project_list_offset.set(list_state.offset());
            // On the block's right border, inset past its corners.
            let area = chunks[1];
            Self::draw_project_list_scrollbar(
                state,
                frame,
                Rect {
                    y: area.y + 1,
                    height: area.height.saturating_sub(2),
                    ..area
                },
                area.height.saturating_sub(2),
            );
        } else {
            let options = Paragraph::new(
                "\n  [p] Open existing project\n  [n] Create new project in current directory\n",
            )
            .block(
                Block::default()
                    .title(" Options ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(dimmed_color)),
            );
            frame.render_widget(options, chunks[1]);
        }

        // Footer: a warning takes the line while it lasts, as on the board.
        let warning = state
            .warning_message
            .as_ref()
            .filter(|(_, created)| created.elapsed() < std::time::Duration::from_secs(5));
        let footer = if let Some((msg, _)) = warning {
            Paragraph::new(format!(" {} ", msg))
                .style(Style::default().fg(Color::Yellow))
                .block(Block::default().borders(Borders::ALL))
        } else {
            let footer_text = if state.update_available.is_some() {
                " [p] projects  [n] new project  [u] update  [q] quit "
            } else {
                " [p] projects  [n] new project  [q] quit "
            };
            Paragraph::new(footer_text)
                .style(Style::default().fg(dimmed_color))
                .block(Block::default().borders(Borders::ALL))
        };
        frame.render_widget(footer, chunks[2]);

        // `handle_key` gives an open popup every key in both modes, so each one
        // reachable from here has to be drawn here too.
        if let Some(ref popup) = state.update_popup {
            draw_update_popup(state, popup, frame, area);
        }
        if let Some(ref editor) = state.config_editor {
            draw_config_editor(state, editor, frame, area);
        }
        if let Some(ref popup) = state.init_repo_popup {
            let lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    popup.path.display().to_string(),
                    Style::default().fg(Color::White).bold(),
                )),
                Line::from("is not a git repository."),
                Line::from(""),
                Line::from("Run `git init` here and create the project?"),
                Line::from(""),
                Line::from(Span::styled(
                    "[y] create   [n/Esc] cancel",
                    Style::default().fg(hex_to_color(&state.config.theme.color_accent)),
                )),
            ];
            draw_text_popup(frame, area, " New Project ", lines);
        }
        if let Some(ref popup) = state.diff_popup {
            Self::draw_diff_popup(state, popup, frame, area);
        }
    }

    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        // Handle PR status popup if open (loading/success/error)
        if let Some(ref popup) = self.state.pr_status_popup {
            // Only allow closing if not in Creating/Pushing state
            if popup.status != PrCreationStatus::Creating
                && popup.status != PrCreationStatus::Pushing
                && matches!(key.code, KeyCode::Enter | KeyCode::Esc)
            {
                self.state.pr_status_popup = None;
            }
            return Ok(());
        }

        // Handle Move confirmation popup if open (phase incomplete)
        if self.state.move_confirm_popup.is_some() {
            return self.handle_move_confirm_key(key);
        }

        // Handle Done confirmation popup if open
        if self.state.done_confirm_popup.is_some() {
            return self.handle_done_confirm_key(key);
        }

        // Handle Delete confirmation popup if open
        if self.state.delete_confirm_popup.is_some() {
            return self.handle_delete_confirm_key(key);
        }

        // Handle Archive confirmation popup if open
        if self.state.archive_confirm_popup.is_some() {
            return self.handle_archive_confirm_key(key);
        }

        // Handle Review confirmation popup if open
        if self.state.review_confirm_popup.is_some() {
            return self.handle_review_confirm_key(key);
        }

        // Handle update popup if open
        if self.state.update_popup.is_some() {
            return self.handle_update_popup_key(key);
        }

        // Handle trust confirmation popup if open
        if self.state.trust_confirm_popup.is_some() {
            return self.handle_trust_confirm_key(key);
        }

        if self.state.join_confirm_popup.is_some() {
            return self.handle_join_confirm_key(key);
        }

        if self.state.init_repo_popup.is_some() {
            return self.handle_init_repo_confirm_key(key);
        }

        if self.state.restart_research_popup.is_some() {
            return self.handle_restart_research_confirm_key(key);
        }

        if self.state.repo_remove_popup.is_some() {
            return self.handle_repo_remove_key(key);
        }

        if self.state.repo_add_popup.is_some() {
            return self.handle_repo_add_key(key);
        }

        // Handle diff popup if open
        if self.state.diff_popup.is_some() {
            return self.handle_diff_popup_key(key);
        }

        if self.state.file_browser.is_some() {
            return self.handle_file_browser_key(key);
        }

        // Handle dependency-graph overlay if open
        if self.state.dep_graph_popup.is_some() {
            return self.handle_dep_graph_key(key);
        }

        // Handle the repo-sync overlay if shown
        if self.state.sync_popup.as_ref().is_some_and(|p| p.visible) {
            return self.handle_sync_popup_key(key);
        }

        // Handle the mobile overlay if open
        if self.state.mobile_popup.is_some() {
            return self.handle_mobile_key(key);
        }

        // Handle PR confirmation popup if open
        if self.state.pr_confirm_popup.is_some() {
            return self.handle_pr_confirm_key(key);
        }

        // Handle plugin selection popup if open
        if self.state.plugin_select_popup.is_some() {
            return self.handle_plugin_select_key(key);
        }

        // Handle the config editor if open
        if self.state.config_editor.is_some() {
            return self.handle_config_editor_key(key);
        }

        // Handle the help overlay if open
        if self.state.help_scroll.is_some() {
            return self.handle_help_key(key);
        }

        // Handle task search popup if open
        if self.state.task_search.is_some() {
            return self.handle_task_search_key(key);
        }

        // Handle shell popup if open
        if self.state.shell_popup.is_some() {
            return self.handle_shell_popup_key(key);
        }

        // Handle based on mode (Dashboard vs Project)
        match &self.state.mode {
            AppMode::Dashboard => self.handle_dashboard_key(key.code),
            AppMode::Project(_) if self.state.wizard.is_some() => self.handle_wizard_key(key),
            AppMode::Project(_) => {
                // Ctrl+f = open the selected task in the in-app fullscreen view.
                if key.code == KeyCode::Char('f')
                    && key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL)
                {
                    self.open_selected_task_fullscreen()?;
                    return Ok(());
                }
                self.handle_normal_key(key.code)
            }
        }
    }

    fn handle_done_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.done_confirm_popup.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    // Confirmed - force move to Done
                    self.state.done_confirm_popup = None;
                    self.force_move_to_done(&popup.task_id)?;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    // Cancelled
                    self.state.done_confirm_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_move_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.move_confirm_popup.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.state.move_confirm_popup = None;
                    // A refresh can reorder the board while the popup is open;
                    // the move acts on the selection, so it must still be the
                    // task the question was asked about.
                    let selected = self.state.board.selected_task().map(|t| t.id.as_str());
                    if selected != Some(popup.task_id.as_str()) {
                        self.state.warning_message = Some((
                            "Selection changed while confirming; move cancelled.".to_string(),
                            Instant::now(),
                        ));
                        return Ok(());
                    }
                    self.state.skip_move_confirm = true;
                    self.move_task_right()?;
                    self.state.skip_move_confirm = false;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.state.move_confirm_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_delete_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.delete_confirm_popup.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    // Confirmed - delete the task
                    self.state.delete_confirm_popup = None;
                    self.perform_delete_task(&popup.task_id)?;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    // Cancelled
                    self.state.delete_confirm_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_archive_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.archive_confirm_popup.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.state.archive_confirm_popup = None;
                    self.perform_archive(&popup.ids)?;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.state.archive_confirm_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_review_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.review_confirm_popup.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') if popup.nothing_to_pr.is_none() => {
                    // Yes - create PR and move to review
                    self.state.review_confirm_popup = None;
                    self.move_running_to_review_with_pr(&popup.task_id)?;
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    // No - just move to review without PR
                    self.state.review_confirm_popup = None;
                    self.move_running_to_review_without_pr(&popup.task_id)?;
                }
                KeyCode::Esc => {
                    // Cancelled - don't move
                    self.state.review_confirm_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn open_update_popup(&mut self) {
        if let Some(info) = self.state.update_available.clone() {
            self.state.update_popup = Some(UpdatePopup {
                info,
                status: None,
                installing: false,
            });
        }
    }

    /// `[u]` popup: Enter installs, Esc closes.
    ///
    /// The install runs on a background thread — it downloads and verifies a
    /// tarball, which must not block the event loop — and reports through
    /// `update_install_rx` like every other background operation here.
    fn handle_update_popup_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(popup) = self.state.update_popup.as_mut() else {
            return Ok(());
        };
        // Ignore everything while the swap is in flight: a second Enter would
        // start a competing download into the same staging directory.
        if popup.installing {
            return Ok(());
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.state.update_popup = None;
            }
            KeyCode::Enter => {
                // Already finished (success or failure) — Enter closes.
                if popup.status.is_some() {
                    self.state.update_popup = None;
                    return Ok(());
                }
                let tag = popup.info.tag.clone();
                let latest = popup.info.latest.to_string();
                popup.installing = true;
                let (tx, rx) = mpsc::channel();
                self.state.update_install_rx = Some(rx);
                std::thread::spawn(move || {
                    let result = crate::update::install::install_release(&tag, &mut |_| {})
                        .map(|_| {
                            // The running process still holds the old inode;
                            // tmux sessions and their agents are untouched.
                            format!("agtx {latest} installed — restart agtx to apply")
                        })
                        .map_err(|e| e.to_string());
                    let _ = tx.send(result);
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Answer the trust prompt.
    ///
    /// This decides whether shell commands the user has not read are allowed to
    /// run, so it takes a deliberate `y`. Accepting any key would let typing
    /// ahead after launch, or reaching for an unrelated shortcut, grant it.
    fn handle_trust_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {}
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.state.trust_confirm_popup = None;
                self.state.warning_message = Some((
                    "Left untrusted. init_script, cleanup_script and copy_files stay disabled."
                        .to_string(),
                    Instant::now(),
                ));
                return Ok(());
            }
            // Anything else leaves the question on screen rather than guessing.
            _ => return Ok(()),
        }

        if let Some(popup) = self.state.trust_confirm_popup.clone() {
            self.state.trust_confirm_popup = None;
            // Trust the project: save hash to trust store
            let mut store = crate::config::TrustStore::load().unwrap_or_default();
            if let Err(e) = store.trust_project(&popup.project_path) {
                self.state.warning_message =
                    Some((format!("Failed to trust project: {}", e), Instant::now()));
                return Ok(());
            }
            // Re-enable scripts by reloading project config and re-merging
            let project_config =
                crate::config::ProjectConfig::load(&popup.project_path).unwrap_or_default();
            let global_config = crate::config::GlobalConfig::load().unwrap_or_default();
            self.state.config = crate::config::MergedConfig::merge(&global_config, &project_config);
            self.state.flags.no_init_scripts = false;
            self.state.warning_message = Some((
                "Project trusted. init_script, cleanup_script, and copy_files are now active."
                    .to_string(),
                Instant::now(),
            ));
        }
        Ok(())
    }

    /// `J` on a sidebar row: offer to join that repository's own board into the
    /// workspace it is listed under. Refusals are reported now, before asking.
    fn open_join_confirm(&mut self, project: &ProjectInfo) {
        let ProjectKind::Repo(rel) = &project.kind else {
            self.state.warning_message = Some((
                "Join works on a repository row under a workspace".to_string(),
                Instant::now(),
            ));
            return;
        };
        let workspace_root = PathBuf::from(&project.path);
        let Some(repo) =
            crate::workspace::Workspace::load(&workspace_root).and_then(|ws| ws.repo(rel).cloned())
        else {
            self.state.warning_message = Some((
                format!("Join: `{rel}` is no longer a repository of this workspace"),
                Instant::now(),
            ));
            return;
        };
        let repo_root = repo.root.canonicalize().unwrap_or(repo.root);
        // Checked before the repository's DB is opened: opening one creates it.
        if !matches!(
            self.state
                .global_db
                .get_project_by_path(&repo_root.to_string_lossy()),
            Ok(Some(_))
        ) {
            self.state.warning_message = Some((
                format!(
                    "Join: {} has no agtx board of its own — nothing to join",
                    repo_root.display()
                ),
                Instant::now(),
            ));
            return;
        }
        let source = match Database::open_project(&repo_root) {
            Ok(db) => db,
            Err(e) => {
                self.state.warning_message = Some((format!("Join: {e:#}"), Instant::now()));
                return;
            }
        };
        if let Err(e) = crate::join::check_join(
            &workspace_root,
            &repo_root,
            &self.state.global_db,
            &source,
            self.state.tmux_ops.as_ref(),
        ) {
            self.state.warning_message = Some((format!("Join: {e:#}"), Instant::now()));
            return;
        }
        let task_count = source.get_all_tasks().map(|t| t.len()).unwrap_or(0);
        self.state.join_confirm_popup = Some(JoinConfirmPopup {
            workspace_root,
            repo_root,
            task_count,
        });
    }

    /// `R` on a Backlog task: start research, or — when the task already has a
    /// session — ask before restarting it, since that closes the running agent.
    fn research_key(&mut self) -> Result<()> {
        let Some(task) = self.state.board.selected_task() else {
            return Ok(());
        };
        if task.status != TaskStatus::Backlog {
            return Ok(());
        }
        let task_id = task.id.clone();
        if task.session_name.is_none() {
            return self.start_research(&task_id, false);
        }
        if self.state.setup_rx.is_some() {
            self.state.warning_message = Some((
                "A worktree setup is already running — try again shortly".to_string(),
                Instant::now(),
            ));
            return Ok(());
        }
        self.state.restart_research_popup = Some(RestartResearchConfirmPopup {
            task_id,
            task_title: task.title.clone(),
        });
        Ok(())
    }

    /// Restarting closes a live agent, so it takes a deliberate `y`.
    fn handle_restart_research_confirm_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {}
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.state.restart_research_popup = None;
                return Ok(());
            }
            _ => return Ok(()),
        }
        let Some(popup) = self.state.restart_research_popup.take() else {
            return Ok(());
        };
        // Re-check: the task may have moved on while the popup was open.
        let task = self
            .state
            .db
            .as_ref()
            .and_then(|db| db.get_task(&popup.task_id).ok().flatten());
        match task {
            Some(t) if t.status == TaskStatus::Backlog => {
                let restart = t.session_name.is_some();
                self.start_research(&t.id, restart)
            }
            _ => {
                self.state.warning_message = Some((
                    "The task is no longer in Backlog — research not restarted".to_string(),
                    Instant::now(),
                ));
                Ok(())
            }
        }
    }

    /// One-way and board-changing, so it takes a deliberate `y`, like trust.
    fn handle_join_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {}
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.state.join_confirm_popup = None;
                return Ok(());
            }
            _ => return Ok(()),
        }
        let Some(popup) = self.state.join_confirm_popup.take() else {
            return Ok(());
        };
        let message = match self.join_repo_into_workspace(&popup) {
            Ok(report) => {
                let mut msg = format!(
                    "Joined `{}` into the workspace: {} task(s) moved",
                    report.rel, report.moved
                );
                for w in &report.warnings {
                    msg.push_str(" — ");
                    msg.push_str(w);
                }
                msg
            }
            Err(e) => format!("Join failed: {e:#}"),
        };
        self.state.warning_message = Some((message, Instant::now()));
        Ok(())
    }

    /// Run the join, then show the workspace narrowed to the joined repository
    /// and point the moved worktrees' agent configs at the workspace.
    fn join_repo_into_workspace(
        &mut self,
        popup: &JoinConfirmPopup,
    ) -> Result<crate::join::JoinReport> {
        let source = Database::open_project(&popup.repo_root)?;
        // Its own connection even when the workspace is the open board: the
        // import is one transaction, and WAL lets the board keep reading.
        let mut target = Database::open_project(&popup.workspace_root)?;
        let report = crate::join::join_repo(
            &popup.workspace_root,
            &popup.repo_root,
            &self.state.global_db,
            &source,
            &mut target,
            self.state.tmux_ops.as_ref(),
        )?;
        let workspace = ProjectInfo {
            name: crate::join::board_name(&popup.workspace_root),
            path: popup.workspace_root.to_string_lossy().to_string(),
            kind: ProjectKind::Repo(report.rel.clone()),
        };
        // The join is done and recorded; failing to show it must not read as
        // a failed join.
        let mut report = report;
        if let Err(e) = self
            .switch_to_project_keep_sidebar(&workspace)
            .and_then(|_| self.refresh_projects())
        {
            tracing::warn!(error = %e, "join: could not switch to the workspace board");
            report
                .warnings
                .push(format!("could not open the workspace board: {e:#}"));
        }
        self.redeploy_stale_worktree_configs();
        Ok(report)
    }

    /// Why the workspace row `project` cannot have its repository list edited
    /// from here: it must be a workspace's row, and that workspace the open
    /// board (moving the cursor switches boards, so a failed switch is the
    /// only way they differ).
    fn repo_edit_refusal(&self, project: &ProjectInfo, verb: &str) -> Option<String> {
        if project.kind == ProjectKind::Project {
            return Some(format!("{verb} works on a workspace's rows in the sidebar"));
        }
        let open = self
            .state
            .project_path
            .as_ref()
            .is_some_and(|p| crate::join::same_path(p, Path::new(&project.path)));
        (!open).then(|| format!("{verb}: open this workspace's board first"))
    }

    /// Tasks in the repository `rel` of the open board: (not Done, Done).
    /// Epics count — an epic stored in the repository would be left naming
    /// one the board no longer has.
    fn tasks_in_repo(&self, rel: &str) -> (usize, usize) {
        let tasks = self
            .state
            .db
            .as_ref()
            .and_then(|db| db.get_all_tasks().ok())
            .unwrap_or_default();
        tasks
            .iter()
            .filter(|t| t.repo_path.as_deref() == Some(rel))
            .fold((0, 0), |(open, done), t| {
                if t.status == TaskStatus::Done {
                    (open, done + 1)
                } else {
                    (open + 1, done)
                }
            })
    }

    /// Why `rel` cannot come off the workspace at `workspace_root` now, if it
    /// cannot. Checked when the popup opens and again on `y`.
    fn repo_removal_refusal(&self, workspace_root: &Path, rel: &str) -> Option<String> {
        let Some(repo) =
            crate::workspace::Workspace::load(workspace_root).and_then(|ws| ws.repo(rel).cloned())
        else {
            return Some(format!(
                "Remove: `{rel}` is no longer a repository of this workspace"
            ));
        };
        let (open, _) = self.tasks_in_repo(rel);
        if open > 0 {
            return Some(format!(
                "Remove: {open} open task(s) in `{rel}` — finish or delete them first"
            ));
        }
        // A joined repository whose workspace stops listing it opens its own,
        // stale, pre-join board again.
        let repo_root = repo.root.canonicalize().unwrap_or(repo.root);
        let joined_here = self
            .state
            .global_db
            .get_project_by_path(&repo_root.to_string_lossy())
            .ok()
            .flatten()
            .and_then(|p| p.joined_into)
            .is_some_and(|ws| crate::join::same_path(Path::new(&ws), workspace_root));
        if joined_here {
            return Some(format!(
                "Remove: `{rel}` was joined into this workspace — its own board would come back"
            ));
        }
        None
    }

    /// `L` on a project list (sidebar or dashboard): show the row's recent
    /// commits in the read-only text popup.
    fn open_repo_history(&mut self, project: &ProjectInfo) {
        let Some(dir) = history_repo_dir(project) else {
            self.state.warning_message = Some((
                "History works on a repository row".to_string(),
                Instant::now(),
            ));
            return;
        };
        let content = self.state.git_ops.log(&dir, REPO_HISTORY_COMMITS);
        let title = match &project.kind {
            ProjectKind::Repo(rel) => rel.clone(),
            _ => project.name.clone(),
        };
        self.state.diff_popup = Some(DiffPopup {
            kind: TextPopupKind::History,
            title,
            diff_content: content,
            scroll_offset: 0,
        });
    }

    /// `x` on a sidebar repo row: offer to take that repository off the
    /// workspace's board. Refusals are reported now, before asking.
    fn open_repo_remove(&mut self, project: &ProjectInfo) {
        let refusal = match &project.kind {
            ProjectKind::Repo(_) => self.repo_edit_refusal(project, "Remove"),
            _ => Some("Remove works on a repository row under a workspace".to_string()),
        };
        if let Some(msg) = refusal {
            self.state.warning_message = Some((msg, Instant::now()));
            return;
        }
        let ProjectKind::Repo(rel) = &project.kind else {
            return;
        };
        let workspace_root = PathBuf::from(&project.path);
        if let Some(msg) = self.repo_removal_refusal(&workspace_root, rel) {
            self.state.warning_message = Some((msg, Instant::now()));
            return;
        }
        let materialises = ProjectConfig::load(&workspace_root)
            .map(|c| c.repos.is_none())
            .unwrap_or(false);
        self.state.repo_remove_popup = Some(RepoRemovePopup {
            workspace_root,
            rel: rel.clone(),
            done_count: self.tasks_in_repo(rel).1,
            materialises,
        });
    }

    /// Changes what the board shows, so it takes a deliberate `y`, like join.
    fn handle_repo_remove_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {}
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.state.repo_remove_popup = None;
                return Ok(());
            }
            _ => return Ok(()),
        }
        let Some(popup) = self.state.repo_remove_popup.take() else {
            return Ok(());
        };
        let message = match self.remove_repo_from_workspace(&popup) {
            Ok(notes) => with_notes(
                format!(
                    "Removed `{}` from the workspace board (its worktrees, branches and directory are untouched)",
                    popup.rel
                ),
                &notes,
            ),
            Err(e) => format!("Remove failed: {e:#}"),
        };
        self.state.warning_message = Some((message, Instant::now()));
        Ok(())
    }

    fn remove_repo_from_workspace(&mut self, popup: &RepoRemovePopup) -> Result<Vec<String>> {
        if let Some(msg) = self.repo_removal_refusal(&popup.workspace_root, &popup.rel) {
            anyhow::bail!(msg);
        }
        let config = ProjectConfig::load(&popup.workspace_root)?;
        let repos =
            crate::workspace::repos_after_removal(&popup.workspace_root, &config, &popup.rel)
                .ok_or_else(|| anyhow::anyhow!("`{}` is not in the workspace", popup.rel))?;
        let root = popup.workspace_root.to_string_lossy().into_owned();
        let removed_at = self
            .state
            .projects
            .iter()
            .position(|p| p.path == root && p.kind == ProjectKind::Repo(popup.rel.clone()));
        let mut notes = self.write_workspace_repos(&popup.workspace_root, repos)?;
        // The config is written by now: a failure to move the cursor is a
        // note, not a failed removal.
        if let Some(at) = removed_at {
            if let Err(e) = self.select_row_above_removed(&root, at) {
                notes.push(format!("selecting the row above failed: {e:#}"));
            }
        }
        Ok(notes)
    }

    /// After a repository row at `removed_at` is gone, put the cursor on the
    /// row that was above it — the previous repository, or the workspace's
    /// header when the first one went — and narrow the board to match. The
    /// rebuilt list would otherwise land on the header, because the removal
    /// drops the repository filter it was found by.
    fn select_row_above_removed(&mut self, workspace_path: &str, removed_at: usize) -> Result<()> {
        let target = removed_at.saturating_sub(1);
        let Some(row) = self.state.projects.get(target).cloned() else {
            return Ok(());
        };
        if row.path != workspace_path || row.kind == ProjectKind::Project {
            return Ok(());
        }
        self.state.selected_project = target;
        self.switch_to_project_keep_sidebar(&row)
    }

    /// `a` on a workspace's sidebar row: pick a child repository its `repos`
    /// list leaves out. The picker always opens, so an empty list explains
    /// itself, and child folders that are not git repositories are named
    /// rather than silently missing.
    fn open_repo_add(&mut self, project: &ProjectInfo) {
        if let Some(msg) = self.repo_edit_refusal(project, "Add") {
            self.state.warning_message = Some((msg, Instant::now()));
            return;
        }
        let workspace_root = PathBuf::from(&project.path);
        let config = ProjectConfig::load(&workspace_root).unwrap_or_default();
        let (repos, other_dirs): (Vec<_>, Vec<_>) =
            crate::workspace::unlisted_children(&workspace_root, &config)
                .into_iter()
                .partition(|c| c.is_repo);
        self.state.repo_add_popup = Some(RepoAddPopup {
            workspace_root,
            repos: repos.into_iter().map(|c| c.rel).collect(),
            other_dirs: other_dirs.into_iter().map(|c| c.rel).collect(),
            auto_discovery: config.repos.is_none(),
            selected: 0,
        });
    }

    fn handle_repo_add_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(popup) = self.state.repo_add_popup.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if popup.selected + 1 < popup.repos.len() {
                    popup.selected += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                popup.selected = popup.selected.saturating_sub(1);
            }
            KeyCode::Esc | KeyCode::Char('q') => self.state.repo_add_popup = None,
            KeyCode::Enter => {
                let Some(popup) = self.state.repo_add_popup.take() else {
                    return Ok(());
                };
                let Some(rel) = popup.repos.get(popup.selected).cloned() else {
                    return Ok(());
                };
                let message = match self.add_repo_to_workspace(&popup.workspace_root, &rel) {
                    Ok(notes) => {
                        with_notes(format!("Added `{rel}` to the workspace board"), &notes)
                    }
                    Err(e) => format!("Add failed: {e:#}"),
                };
                self.state.warning_message = Some((message, Instant::now()));
            }
            _ => {}
        }
        Ok(())
    }

    fn add_repo_to_workspace(&mut self, workspace_root: &Path, rel: &str) -> Result<Vec<String>> {
        if !crate::git::is_git_toplevel(&workspace_root.join(rel)) {
            anyhow::bail!("`{rel}` is not a git repository");
        }
        let config = ProjectConfig::load(workspace_root)?;
        let repos = crate::workspace::repos_after_addition(&config, rel);
        self.write_workspace_repos(workspace_root, repos)
    }

    /// Write a workspace's `repos` list and show the board it describes.
    ///
    /// Trust is read before the save and restored after it: the save changes
    /// the config's hash, which is what trust is. Nothing on disk besides the
    /// config is touched — not a worktree, a branch, or the repository.
    /// Returns what the user should still hear about once the write succeeded.
    fn write_workspace_repos(&mut self, root: &Path, repos: Vec<String>) -> Result<Vec<String>> {
        let was_trusted = crate::config::TrustStore::load()
            .map(|store| store.is_trusted(root))
            .unwrap_or(false);
        let mut config = ProjectConfig::load(root)?;
        config.repos = Some(repos);
        config.save(root)?;
        let mut notes = Vec::new();
        if let Err(e) = crate::config::TrustStore::retrust_after_agtx_write(root, was_trusted) {
            notes.push(format!("re-trusting the workspace failed: {e}"));
        }
        // Rebuilds the rows and drops a repository filter the workspace no
        // longer has, so the board widens to the whole workspace.
        self.refresh_projects()?;
        self.refresh_tasks()?;
        if self.state.selected_project >= self.state.projects.len() {
            self.state.selected_project = self.state.projects.len().saturating_sub(1);
        }
        if let Some(w) = self.workspace_startup_warning() {
            notes.push(w);
        }
        Ok(notes)
    }

    /// Keys while the `?` overlay is up. It is a reference, so it only scrolls
    /// and closes.
    fn handle_help_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(scroll) = self.state.help_scroll else {
            return Ok(());
        };
        // The renderer clamps to what actually fits; this only has to keep the
        // offset inside the table.
        // Clamp to what the last frame could actually show, not to the table
        // length: an offset past the final screenful looks like a dead key.
        let last = self.state.help_max_scroll.get();
        let clamp = |row: i64| -> usize { row.clamp(0, last as i64) as usize };

        // The same chords the task pane scrolls with, from the same table.
        if let Some(action) = scroll_action_for(key) {
            self.state.help_scroll = Some(match action {
                PopupScroll::Up(lines) => clamp(scroll as i64 - lines as i64),
                PopupScroll::Down(lines) => clamp(scroll as i64 + lines as i64),
                PopupScroll::Bottom => last,
            });
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
                self.state.help_scroll = None;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.state.help_scroll = Some(clamp(scroll as i64 + 1));
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.state.help_scroll = Some(clamp(scroll as i64 - 1));
            }
            KeyCode::Home => self.state.help_scroll = Some(0),
            KeyCode::End => self.state.help_scroll = Some(last),
            _ => {}
        }
        Ok(())
    }

    /// Open the config editor on the configs as they are on disk.
    ///
    /// Loaded fresh rather than reconstructed from `state.config`: that is a
    /// *merged* view, and writing it back would bake every global default into
    /// the project file as an explicit override.
    fn open_config_editor(&mut self) {
        let global = GlobalConfig::load().unwrap_or_default();
        let project = self
            .state
            .project_path
            .as_ref()
            .map(|path| ProjectConfig::load(path).unwrap_or_default());

        let agents: Vec<String> = agent::known_agents().into_iter().map(|a| a.name).collect();

        let mut plugins: Vec<String> = skills::BUNDLED_PLUGINS
            .iter()
            .map(|(name, _, _)| name.to_string())
            .collect();
        for custom in skills::discover_custom_plugins(self.state.project_path.as_deref()) {
            if !plugins.contains(&custom.name) {
                plugins.push(custom.name);
            }
        }

        self.state.config_editor = Some(ConfigEditor::open(global, project, &agents, &plugins));
    }

    fn handle_config_editor_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(editor) = self.state.config_editor.as_mut() else {
            return Ok(());
        };
        let action = editor.handle_key(key);
        // Preview the theme as it is edited. Theme is global-only, so the
        // merged config's copy can simply be replaced — no merge to redo, and
        // every draw call already reads it. `reload_config` on close is what
        // puts back an unsaved experiment.
        let previewed = editor.global.theme.clone();
        self.state.config.theme = previewed;

        match action {
            EditorAction::None => Ok(()),
            EditorAction::Close => {
                self.state.config_editor = None;
                // Drop any previewed theme that was never saved.
                self.reload_config();
                Ok(())
            }
            EditorAction::Save => self.save_config_editor(),
        }
    }

    /// Write both configs, restore the project's trust, and re-merge.
    fn save_config_editor(&mut self) -> Result<()> {
        let Some(editor) = self.state.config_editor.as_mut() else {
            return Ok(());
        };
        let global = editor.global.clone();
        let project = editor.project.clone();

        if let Err(e) = global.save() {
            editor.status = Some(format!("Could not save global config: {e}"));
            return Ok(());
        }

        if let (Some(project), Some(path)) = (project, self.state.project_path.clone()) {
            // Trust is a hash of this file, so read it before the write. See
            // `TrustStore::retrust_after_agtx_write` — the user authored these
            // changes in agtx's own UI, which is the consent the hash protects.
            let was_trusted = crate::config::TrustStore::load()
                .map(|store| store.is_trusted(&path))
                .unwrap_or(false);
            if let Err(e) = project.save(&path) {
                if let Some(editor) = self.state.config_editor.as_mut() {
                    editor.status = Some(format!("Could not save project config: {e}"));
                }
                return Ok(());
            }
            if let Err(e) = crate::config::TrustStore::retrust_after_agtx_write(&path, was_trusted)
            {
                self.state.warning_message = Some((
                    format!("Config saved, but re-trusting the project failed: {e}"),
                    Instant::now(),
                ));
            }
        }

        self.reload_config();
        if let Some(editor) = self.state.config_editor.as_mut() {
            editor.mark_saved("Saved. Worktree settings apply to new tasks.");
        }
        Ok(())
    }

    /// Re-read both configs from disk and rebuild everything derived from them.
    fn reload_config(&mut self) {
        let global = GlobalConfig::load().unwrap_or_default();
        let project = self
            .state
            .project_path
            .as_ref()
            .map(|path| ProjectConfig::load(path).unwrap_or_default())
            .unwrap_or_default();
        self.state.config = MergedConfig::merge(&global, &project);
        self.state.cached_plugin = Some(load_plugin_if_configured(
            &self.state.config,
            self.state.project_path.as_deref(),
        ));
    }

    fn open_plugin_select_popup(&mut self) {
        let current = self
            .state
            .config
            .workflow_plugin
            .as_deref()
            .unwrap_or("agtx");
        let mut options = vec![PickOption {
            name: "agtx".to_string(),
            label: "agtx".to_string(),
            description: "Built-in workflow with skills and prompts".to_string(),
            active: current == "agtx",
        }];
        for (name, desc, _content) in skills::BUNDLED_PLUGINS {
            if *name == "agtx" {
                continue;
            }
            options.push(PickOption {
                name: name.to_string(),
                label: name.to_string(),
                description: desc.to_string(),
                active: current == *name,
            });
        }
        let agent_name = &self.state.config.default_agent;
        for custom in skills::discover_custom_plugins(self.state.project_path.as_deref()) {
            if !custom.plugin.supports_agent(agent_name) {
                continue;
            }
            options.push(PickOption {
                name: custom.name.clone(),
                label: custom.name.clone(),
                description: custom.description,
                active: current == custom.name,
            });
        }
        let selected = options.iter().position(|o| o.active).unwrap_or(0);
        self.state.plugin_select_popup = Some(PluginSelectPopup { selected, options });
    }

    fn handle_plugin_select_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(ref mut popup) = self.state.plugin_select_popup {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    if popup.selected < popup.options.len().saturating_sub(1) {
                        popup.selected += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if popup.selected > 0 {
                        popup.selected -= 1;
                    }
                }
                KeyCode::Enter => {
                    let name = popup.options[popup.selected].name.clone();
                    self.state.plugin_select_popup = None;
                    self.install_plugin(&name)?;
                }
                KeyCode::Esc => {
                    self.state.plugin_select_popup = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn install_plugin(&mut self, plugin_name: &str) -> Result<()> {
        let Some(project_path) = self.state.project_path.clone() else {
            return Ok(());
        };

        // Read trust *before* the write: saving the config changes its hash,
        // which is what trust is. See `TrustStore::retrust_after_agtx_write`.
        let was_trusted = crate::config::TrustStore::load()
            .map(|store| store.is_trusted(&project_path))
            .unwrap_or(false);

        // Load current project config
        let mut project_config = ProjectConfig::load(&project_path).unwrap_or_default();

        if plugin_name.is_empty() || plugin_name == "agtx" {
            // agtx is the default — clear explicit setting
            project_config.workflow_plugin = None;
        } else {
            // Find bundled plugin content and write it
            if let Some((_name, _desc, content)) = skills::BUNDLED_PLUGINS
                .iter()
                .find(|(n, _, _)| *n == plugin_name)
            {
                let plugin_dir = project_path.join(".agtx").join("plugins").join(plugin_name);
                let _ = std::fs::create_dir_all(&plugin_dir);
                let _ = std::fs::write(plugin_dir.join("plugin.toml"), content);
            }
            project_config.workflow_plugin = Some(plugin_name.to_string());
        }

        // Save project config
        project_config.save(&project_path)?;

        // The save just invalidated the trust hash. Restore the prior decision
        // so picking a plugin does not untrust the project behind the user's
        // back; a project that was already untrusted stays that way.
        if let Err(e) =
            crate::config::TrustStore::retrust_after_agtx_write(&project_path, was_trusted)
        {
            self.state.warning_message = Some((
                format!("Plugin set, but re-trusting the project failed: {}", e),
                Instant::now(),
            ));
        }

        // Refresh merged config and cached plugin
        let global_config = GlobalConfig::load().unwrap_or_default();
        self.state.config = MergedConfig::merge(&global_config, &project_config);
        self.state.cached_plugin = Some(load_plugin_if_configured(
            &self.state.config,
            Some(&project_path),
        ));

        Ok(())
    }

    fn force_move_to_done(&mut self, task_id: &str) -> Result<()> {
        if let (Some(db), Some(project_path)) = (&self.state.db, self.state.project_path.clone()) {
            if let Some(mut task) = db.get_task(task_id)? {
                let session_name = task.session_name.clone();
                let worktree_path = task.worktree_path.clone();
                let branch_name = task.branch_name.clone();
                let agent = task.agent.clone();

                // Update task status immediately
                task.session_name = None;
                task.worktree_path = None;
                task.status = TaskStatus::Done;
                task.updated_at = chrono::Utc::now();
                db.update_task(&task)?;

                // Same clearing the other transitions do. Without it the card
                // keeps whatever the last refresh saw — a Done task showing
                // "Working" — because nothing refreshes Done to correct it.
                self.state.stuck_task_notified.remove(&task.id);
                self.state.stuck_task_idle_since.remove(&task.id);
                self.state.phase_status_cache.remove(&task.id);

                self.refresh_tasks()?;

                // Cleanup in background (archive, kill tmux, remove worktree)
                let tmux_ops = Arc::clone(&self.state.tmux_ops);
                let git_ops = Arc::clone(&self.state.git_ops);
                let task_id = task.id.clone();
                let repo = self.repo_settings(&task);
                let cleanup_script = repo.cleanup_script;
                let repo_root = repo.root;
                std::thread::spawn(move || {
                    cleanup_task_resources(
                        &task_id,
                        &agent,
                        &branch_name,
                        &session_name,
                        &worktree_path,
                        cleanup_script.as_deref(),
                        &project_path,
                        &repo_root,
                        tmux_ops.as_ref(),
                        git_ops.as_ref(),
                    );
                });
            }
        }
        Ok(())
    }

    fn move_running_to_review_with_pr(&mut self, task_id: &str) -> Result<()> {
        if let Some(db) = &self.state.db {
            if let Some(task) = db.get_task(task_id)? {
                // The task's own agent writes its PR: it is the one installed and
                // configured for this task, which `default_agent` need not be.
                let agent_name = if task.agent.trim().is_empty() {
                    self.state.config.default_agent.clone()
                } else {
                    task.agent.clone()
                };
                let inputs = PrInputs {
                    title: task.title.clone(),
                    description: task.description.clone(),
                    worktree: task.worktree_path.clone(),
                    base: self.pr_base_branch(&task),
                    artifact_paths: crate::tui::pr_description::artifact_paths(
                        self.load_task_plugin(&task).as_ref(),
                    ),
                };

                // Show popup immediately with loading state
                self.state.pr_confirm_popup = Some(PrConfirmPopup {
                    task_id: task_id.to_string(),
                    pr_title: task.title.clone(),
                    pr_body: String::new(),
                    editing_title: true,
                    generating: true,
                    agent: agent_name.clone(),
                    body_scroll: None,
                    body_view: Cell::new((0, 0)),
                });

                // Spawn background thread to generate PR description
                let (tx, rx) = mpsc::channel();
                self.state.pr_generation_rx = Some(rx);

                let git_ops = Arc::clone(&self.state.git_ops);
                let agent_ops = self.state.agent_registry.get(&agent_name);
                let profile_env = self.task_profile_env(&task);
                std::thread::spawn(move || {
                    let result = generate_pr_description(
                        &inputs,
                        git_ops.as_ref(),
                        agent_ops.as_ref(),
                        &profile_env,
                    );
                    let _ = tx.send(result);
                });
            }
        }
        Ok(())
    }

    /// The branch a task's PR targets: the task's recorded base, else its
    /// repository's configured one, else the detected default branch, else
    /// `main`. Resolved against the task's repository, which in a workspace is
    /// not the board root.
    fn pr_base_branch(&self, task: &Task) -> String {
        if let Some(b) = self.configured_base(task) {
            return b;
        }
        git::detect_main_branch(&self.task_repo_root(task)).unwrap_or_else(|_| "main".to_string())
    }

    /// The base a task's settings name: the task's recorded base, else its
    /// repository's configured one. `None` when neither is set — detection is a
    /// local guess, so a PR then targets the remote's default branch instead.
    fn configured_base(&self, task: &Task) -> Option<String> {
        if let Some(b) = task.base_branch.as_deref().map(str::trim) {
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
        let settings = self.repo_settings(task);
        let b = settings.base_branch.trim();
        (!b.is_empty()).then(|| b.to_string())
    }

    fn move_running_to_review_without_pr(&mut self, task_id: &str) -> Result<()> {
        let task = match &self.state.db {
            Some(db) => db.get_task(task_id)?,
            None => None,
        };
        // Read fresh: an MCP request may have moved the task while the dialog
        // was open, and it has then already been sent the review.
        if let Some(mut task) = task {
            if task.status == TaskStatus::Running {
                self.enter_review(&mut task)?;
            }
        }
        self.refresh_tasks()
    }

    /// Records a PR thread's result. On success the task enters Review (and
    /// only then is the review sent); on failure it stays in Running.
    fn finish_pr_result(&mut self, result: PrResult) {
        let outcome = match result.outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                self.state.pr_status_popup = Some(PrStatusPopup {
                    status: PrCreationStatus::Error,
                    pr_url: None,
                    error_message: Some(err),
                });
                return;
            }
        };
        let recorded = self.record_pr_and_enter_review(&result.task_id, &outcome);
        self.state.pr_status_popup = Some(match recorded {
            Ok(()) => PrStatusPopup {
                status: PrCreationStatus::Success,
                pr_url: Some(outcome.pr_url),
                error_message: None,
            },
            // The PR exists; say where, and that the task was not updated.
            Err(e) => PrStatusPopup {
                status: PrCreationStatus::Error,
                pr_url: Some(outcome.pr_url),
                error_message: Some(format!("PR created, but the task was not updated: {e}")),
            },
        });
    }

    fn record_pr_and_enter_review(&mut self, task_id: &str, outcome: &PrOutcome) -> Result<()> {
        let Some(db) = &self.state.db else {
            return Ok(());
        };
        let Some(mut task) = db.get_task(task_id)? else {
            anyhow::bail!("task {task_id} no longer exists");
        };
        if let Some(number) = outcome.pr_number {
            task.pr_number = Some(number);
            task.pr_url = Some(outcome.pr_url.clone());
        }
        if task.status == TaskStatus::Running {
            self.enter_review(&mut task)
        } else {
            // Moved meanwhile (an MCP request): keep its state, record the PR.
            if outcome.pr_number.is_some() {
                task.updated_at = chrono::Utc::now();
                db.update_task(&task)?;
            }
            Ok(())
        }
    }

    fn handle_pr_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        use crossterm::event::KeyModifiers;

        if let Some(ref mut popup) = self.state.pr_confirm_popup {
            match key.code {
                KeyCode::Esc => {
                    self.state.pr_confirm_popup = None;
                }
                KeyCode::Tab => {
                    // Switch between title and body editing
                    popup.editing_title = !popup.editing_title;
                }
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !popup.generating {
                        // Ctrl+s: Submit and create PR
                        let task_id = popup.task_id.clone();
                        let pr_title = popup.pr_title.clone();
                        let pr_body = popup.pr_body.clone();
                        self.state.pr_confirm_popup = None;
                        self.create_pr_and_move_to_review_with_content(
                            &task_id, &pr_title, &pr_body,
                        )?;
                    }
                }
                KeyCode::PageUp => popup.scroll_body_up(),
                KeyCode::PageDown => popup.scroll_body_down(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    popup.scroll_body_up()
                }
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    popup.scroll_body_down()
                }
                KeyCode::Enter => {
                    if popup.editing_title && !popup.generating {
                        // Enter in title: move to body editing
                        popup.editing_title = false;
                    } else if !popup.generating {
                        // Enter in body: add newline
                        popup.pr_body.push('\n');
                        popup.body_scroll = None;
                    }
                }
                KeyCode::Backspace => {
                    if popup.editing_title {
                        popup.pr_title.pop();
                    } else {
                        popup.pr_body.pop();
                        popup.body_scroll = None;
                    }
                }
                KeyCode::Char(c) => {
                    if popup.editing_title {
                        popup.pr_title.push(c);
                    } else {
                        popup.pr_body.push(c);
                        popup.body_scroll = None;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn create_pr_and_move_to_review_with_content(
        &mut self,
        task_id: &str,
        pr_title: &str,
        pr_body: &str,
    ) -> Result<()> {
        if let Some(db) = &self.state.db {
            if let Some(task) = db.get_task(task_id)? {
                // Keep tmux window open - session_name stays set for resume

                // Show loading popup
                self.state.pr_status_popup = Some(PrStatusPopup {
                    status: PrCreationStatus::Creating,
                    pr_url: None,
                    error_message: None,
                });

                // Clone data for background thread
                let task_clone = task.clone();
                let repo_root = self.task_repo_root(&task);
                let base = self.configured_base(&task);
                let pr_title_clone = pr_title.to_string();
                let pr_body_clone = pr_body.to_string();
                let git_ops = Arc::clone(&self.state.git_ops);
                let git_provider_ops = Arc::clone(&self.state.git_provider_ops);
                let agent_ops = self
                    .state
                    .agent_registry
                    .get(&self.state.config.default_agent);

                // Create channel for result
                let (tx, rx) = mpsc::channel();
                self.state.pr_creation_rx = Some(rx);

                // Spawn background thread to create PR
                std::thread::spawn(move || {
                    let result = create_pr_with_content(
                        &task_clone,
                        &repo_root,
                        base.as_deref(),
                        &pr_title_clone,
                        &pr_body_clone,
                        git_ops.as_ref(),
                        git_provider_ops.as_ref(),
                        agent_ops.as_ref(),
                    );
                    let outcome = result
                        .map(|(pr_number, pr_url)| PrOutcome {
                            pr_number: Some(pr_number),
                            pr_url,
                        })
                        .map_err(|e| e.to_string());
                    let _ = tx.send(PrResult {
                        task_id: task_clone.id,
                        outcome,
                    });
                });
            }
        }
        Ok(())
    }

    fn handle_task_search_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        use crossterm::event::KeyModifiers;

        let should_close = match key.code {
            KeyCode::Esc => {
                self.state.task_search = None;
                true
            }
            KeyCode::Enter => {
                // Jump to selected task and open it
                if let Some(ref search) = self.state.task_search {
                    if let Some(m) = search.matches.get(search.selected).cloned() {
                        self.state.board.select_task_by_id(&m.id);
                    }
                }
                self.state.task_search = None;
                // Open the selected task (same as pressing Enter on a task)
                self.open_selected_task()?;
                true
            }
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(ref mut search) = self.state.task_search {
                    if search.selected > 0 {
                        search.selected -= 1;
                    }
                }
                false
            }
            KeyCode::Down | KeyCode::Tab => {
                if let Some(ref mut search) = self.state.task_search {
                    if search.selected < search.matches.len().saturating_sub(1) {
                        search.selected += 1;
                    }
                }
                false
            }
            KeyCode::Char('k') | KeyCode::Char('p')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut search) = self.state.task_search {
                    if search.selected > 0 {
                        search.selected -= 1;
                    }
                }
                false
            }
            KeyCode::Char('j') | KeyCode::Char('n')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut search) = self.state.task_search {
                    if search.selected < search.matches.len().saturating_sub(1) {
                        search.selected += 1;
                    }
                }
                false
            }
            KeyCode::Backspace => {
                if let Some(ref mut search) = self.state.task_search {
                    search.query.pop();
                }
                let query = self
                    .state
                    .task_search
                    .as_ref()
                    .map(|s| s.query.clone())
                    .unwrap_or_default();
                let matches = self.task_matches(&query);
                if let Some(ref mut search) = self.state.task_search {
                    search.matches = matches;
                    search.selected = 0;
                }
                false
            }
            KeyCode::Char(c) => {
                if let Some(ref mut search) = self.state.task_search {
                    search.query.push(c);
                }
                let query = self
                    .state
                    .task_search
                    .as_ref()
                    .map(|s| s.query.clone())
                    .unwrap_or_default();
                let matches = self.task_matches(&query);
                if let Some(ref mut search) = self.state.task_search {
                    search.matches = matches;
                    search.selected = 0;
                }
                false
            }
            _ => false,
        };

        if should_close {
            self.state.task_search = None;
        }

        Ok(())
    }

    /// The board tasks `query` matches — by title, description or id — best
    /// first, at most ten.
    fn task_matches(&self, query: &str) -> Vec<TaskMatch> {
        let mut scored: Vec<(i32, TaskMatch)> = self
            .state
            .board
            .tasks
            .iter()
            .filter_map(|task| {
                task_match_score(task, query).map(|(score, via)| {
                    (
                        score,
                        TaskMatch {
                            id: task.id.clone(),
                            title: task.title.clone(),
                            status: task.status,
                            via,
                        },
                    )
                })
            })
            .collect();

        // Stable: equal scores keep board order.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().take(10).map(|(_, m)| m).collect()
    }

    fn get_all_task_matches(&self, query: &str) -> Vec<(String, String, TaskStatus)> {
        self.task_matches(query)
            .into_iter()
            .map(|m| (m.id, m.title, m.status))
            .collect()
    }

    fn handle_shell_popup_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        use crossterm::event::KeyModifiers;

        if let Some(ref mut popup) = self.state.shell_popup {
            let window_name = popup.window_name.clone();
            let has_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

            // Dismiss escalation note on any key press (before forwarding)
            if popup.escalation_note.is_some() {
                let task_id = popup.task_id.clone();
                popup.escalation_note = None;
                if let Some(id) = task_id {
                    if let Some(db) = &self.state.db {
                        if let Ok(Some(mut task)) = db.get_task(&id) {
                            task.escalation_note = None;
                            task.updated_at = chrono::Utc::now();
                            let _ = db.update_task(&task);
                        }
                    }
                    // Update the in-memory task list too
                    if let Some(t) = self.state.board.tasks.iter_mut().find(|t| t.id == id) {
                        t.escalation_note = None;
                    }
                }
                // Return early so the keypress only dismisses the banner, not forwarded
                return Ok(());
            }

            let scroll_action = scroll_action_for(key);
            if let Some(action) = scroll_action {
                handle_popup_scroll(
                    popup,
                    self.state.input_sink.as_ref(),
                    &mut self.state.warning_message,
                    &window_name,
                    action,
                );
                return Ok(());
            }

            match key.code {
                // Ctrl+q = close popup
                KeyCode::Char('q') if has_ctrl => {
                    // Anything still batched belongs to *this* pane. Deliver it
                    // before the popup — and with it the target — can change,
                    // and before agtx's own next write to this pane (a phase
                    // advance is one keystroke away on the board).
                    flush_pane_input_sync(
                        self.state.input_sink.as_ref(),
                        &mut self.state.warning_message,
                    );
                    self.state.shell_popup = None;
                }
                // Ctrl+f toggles between centered and fullscreen in-app views.
                KeyCode::Char('f') if has_ctrl => {
                    // The resize is a plain tmux subprocess on a different
                    // socket; queued text must reach the pane at the size it was
                    // typed at, so this waits rather than just enqueueing.
                    flush_pane_input_sync(
                        self.state.input_sink.as_ref(),
                        &mut self.state.warning_message,
                    );
                    popup.fullscreen = !popup.fullscreen;
                    let (pane_width, pane_height) = if popup.fullscreen {
                        crossterm::terminal::size()
                            .map(|(width, height)| {
                                (width.saturating_sub(2), height.saturating_sub(4))
                            })
                            .unwrap_or((SHELL_POPUP_CONTENT_WIDTH, 20))
                    } else {
                        let height = crossterm::terminal::size()
                            .map(|(_, height)| {
                                (height as u32 * SHELL_POPUP_HEIGHT_PERCENT as u32 / 100) as u16
                            })
                            .unwrap_or(24);
                        (SHELL_POPUP_CONTENT_WIDTH, height.saturating_sub(4))
                    };
                    let _ =
                        self.state
                            .tmux_ops
                            .resize_window(&window_name, pane_width, pane_height);
                    popup.last_pane_size = Some((pane_width, pane_height));
                    return Ok(());
                }
                _ => {
                    // Forward all other keys to tmux window (including Esc)
                    if let Some(input) = popup_key_input(&window_name, key) {
                        forward_pane_input(
                            self.state.input_sink.as_ref(),
                            &mut self.state.warning_message,
                            input,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_paste(&mut self, text: String) -> Result<()> {
        // Shell popup open: forward paste to the tmux pane with proper bracketed
        // paste sequences. It goes through the broker like every other request,
        // so it cannot overtake characters typed just before it.
        if let Some(ref popup) = self.state.shell_popup {
            let window_name = popup.window_name.clone();
            forward_pane_input(
                self.state.input_sink.as_ref(),
                &mut self.state.warning_message,
                PaneInput::Paste {
                    target: window_name,
                    text,
                },
            );
            return Ok(());
        }

        // While the microphone is open the caret must stay put, as for a key:
        // the transcript lands there.
        if matches!(
            self.state.voice,
            Some(VoiceSession {
                phase: VoicePhase::Recording(_),
                ..
            })
        ) {
            return Ok(());
        }

        // A text step open: insert pasted text at the caret. A title is one
        // line, so a multi-line paste is flattened into it.
        match self.state.wizard_step() {
            Some(WizardStep::Prompt) => self.prompt_mut().insert_str(&text),
            Some(WizardStep::Title) => {
                let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
                self.wizard_mut().title.insert_str(&flat);
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_diff_popup_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(ref mut popup) = self.state.diff_popup {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.state.diff_popup = None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    popup.scroll_offset = popup.scroll_offset.saturating_add(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    popup.scroll_offset = popup.scroll_offset.saturating_sub(1);
                }
                KeyCode::Char('d') | KeyCode::PageDown => {
                    popup.scroll_offset = popup.scroll_offset.saturating_add(20);
                }
                KeyCode::Char('u') | KeyCode::PageUp => {
                    popup.scroll_offset = popup.scroll_offset.saturating_sub(20);
                }
                KeyCode::Char('g') => {
                    popup.scroll_offset = 0;
                }
                KeyCode::Char('G') => {
                    // Go to end
                    let line_count = popup.diff_content.lines().count();
                    popup.scroll_offset = line_count.saturating_sub(10);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_dashboard_key(&mut self, key: KeyCode) -> Result<()> {
        // The same condition the list is drawn under, so keys always go to what
        // is on screen.
        if self.state.show_project_list && !self.state.projects.is_empty() {
            match key {
                KeyCode::Char('q') => self.state.should_quit = true,
                KeyCode::Char('j') | KeyCode::Down => {
                    if self.state.selected_project < self.state.projects.len().saturating_sub(1) {
                        self.state.selected_project += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if self.state.selected_project > 0 {
                        self.state.selected_project -= 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(project) = self
                        .state
                        .projects
                        .get(self.state.selected_project)
                        .cloned()
                    {
                        self.switch_to_project(&project)?;
                        self.state.mode = AppMode::Project(PathBuf::from(&project.path));
                        self.state.sidebar_visible = false;
                    }
                }
                KeyCode::Char('L') => {
                    if let Some(project) =
                        self.state.projects.get(self.state.selected_project).cloned()
                    {
                        self.open_repo_history(&project);
                    }
                }
                KeyCode::Esc => {
                    self.state.show_project_list = false;
                }
                _ => {}
            }
        } else {
            match key {
                KeyCode::Char('q') => self.state.should_quit = true,
                KeyCode::Char('p') if self.state.projects.is_empty() => {
                    self.state.warning_message = Some((
                        "No projects yet. Press [n] to create one in the current directory."
                            .to_string(),
                        Instant::now(),
                    ));
                }
                KeyCode::Char('p') => {
                    self.state.show_project_list = true;
                }
                KeyCode::Char('u') if self.state.update_available.is_some() => {
                    self.open_update_popup();
                }
                KeyCode::Char('n') => {
                    let current_dir = std::env::current_dir()?;
                    self.create_project_at(&current_dir)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Dashboard `n`: open `dir` as a project, asking first when that takes a
    /// `git init`.
    fn create_project_at(&mut self, dir: &Path) -> Result<()> {
        // "No projects yet" stops being true here; do not carry it to the board.
        self.state.warning_message = None;
        if crate::workspace::is_board_root(dir) {
            return self.open_project_at(dir);
        }
        self.state.init_repo_popup = Some(InitRepoConfirmPopup {
            path: dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()),
        });
        Ok(())
    }

    /// Open `dir`, already a board root, as the current project.
    fn open_project_at(&mut self, dir: &Path) -> Result<()> {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let kind = if crate::workspace::is_workspace(&canonical) {
            ProjectKind::Workspace
        } else {
            ProjectKind::Project
        };
        let project = ProjectInfo {
            name,
            path: canonical.to_string_lossy().to_string(),
            kind,
        };
        self.switch_to_project(&project)?;
        self.state.mode = AppMode::Project(canonical);
        self.state.sidebar_visible = false;
        Ok(())
    }

    /// It writes to the user's directory, so only a deliberate `y` proceeds.
    fn handle_init_repo_confirm_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {}
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.state.init_repo_popup = None;
                return Ok(());
            }
            _ => return Ok(()),
        }
        let Some(popup) = self.state.init_repo_popup.take() else {
            return Ok(());
        };
        if let Err(e) = crate::git::init_repo(&popup.path) {
            self.state.warning_message =
                Some((format!("Could not create the project: {e:#}"), Instant::now()));
            return Ok(());
        }
        self.open_project_at(&popup.path)
    }

    fn handle_normal_key(&mut self, key: KeyCode) -> Result<()> {
        // Handle sidebar navigation if focused
        if self.state.sidebar_focused && self.state.sidebar_visible {
            match key {
                KeyCode::Char('q') => self.state.should_quit = true,
                KeyCode::Char('e') => {
                    // Toggle sidebar visibility
                    self.state.sidebar_visible = false;
                    self.state.sidebar_focused = false;
                }
                KeyCode::Char('l') | KeyCode::Right => {
                    // On a folded workspace header, unfold it; anywhere else,
                    // return to the board.
                    match self.state.projects.get(self.state.selected_project).cloned() {
                        Some(row)
                            if row.kind == ProjectKind::Workspace
                                && !self.workspace_is_expanded(&row.path)
                                && repo_count(&self.state.sidebar_all, &row.path) > 0 =>
                        {
                            self.set_workspace_fold(&row.path, true)?;
                            self.set_sidebar_anchor(&row.path);
                        }
                        _ => self.state.sidebar_focused = false,
                    }
                }
                KeyCode::Esc => {
                    // Move focus back to board
                    self.state.sidebar_focused = false;
                }
                KeyCode::Char('h') | KeyCode::Left => {
                    if let Some(row) = self.state.projects.get(self.state.selected_project).cloned()
                    {
                        if row.kind != ProjectKind::Project && self.workspace_is_expanded(&row.path)
                        {
                            self.set_workspace_fold(&row.path, false)?;
                        }
                    }
                }
                KeyCode::Char('z') => {
                    if let Some(row) = self.state.projects.get(self.state.selected_project).cloned()
                    {
                        if row.kind != ProjectKind::Project {
                            let expanded = self.workspace_is_expanded(&row.path);
                            self.set_workspace_fold(&row.path, !expanded)?;
                        }
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if self.state.selected_project < self.state.projects.len().saturating_sub(1) {
                        self.state.selected_project += 1;
                        // Switch to project immediately on cursor move
                        if let Some(project) = self
                            .state
                            .projects
                            .get(self.state.selected_project)
                            .cloned()
                        {
                            self.switch_to_project_keep_sidebar(&project)?;
                        }
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if self.state.selected_project > 0 {
                        self.state.selected_project -= 1;
                        // Switch to project immediately on cursor move
                        if let Some(project) = self
                            .state
                            .projects
                            .get(self.state.selected_project)
                            .cloned()
                        {
                            self.switch_to_project_keep_sidebar(&project)?;
                        }
                    }
                }
                KeyCode::Enter | KeyCode::Char('E') => {
                    if key == KeyCode::Char('E') {
                        self.state.board.focus_active_task();
                    }
                    // An explicit open: this row's workspace becomes the
                    // one shown expanded.
                    if let Some(row) = self.state.projects.get(self.state.selected_project).cloned()
                    {
                        self.set_sidebar_anchor(&row.path);
                    }
                    self.state.sidebar_focused = false;
                }
                KeyCode::Char('J') => {
                    if let Some(project) =
                        self.state.projects.get(self.state.selected_project).cloned()
                    {
                        self.open_join_confirm(&project);
                    }
                }
                KeyCode::Char('x') => {
                    if let Some(project) = self
                        .state
                        .projects
                        .get(self.state.selected_project)
                        .cloned()
                    {
                        self.open_repo_remove(&project);
                    }
                }
                KeyCode::Char('a') => {
                    if let Some(project) = self
                        .state
                        .projects
                        .get(self.state.selected_project)
                        .cloned()
                    {
                        self.open_repo_add(&project);
                    }
                }
                // The footer offers `[F] sync` on every sidebar row. The board
                // already follows the cursor, so the scope is the selected
                // row's: a workspace row syncs every repo, a repo row its own.
                KeyCode::Char('F') => self.start_repo_sync(),
                KeyCode::Char('L') => {
                    if let Some(project) =
                        self.state.projects.get(self.state.selected_project).cloned()
                    {
                        self.open_repo_history(&project);
                    }
                }
                // The sidebar cursor already chose the repo (`repo_filter`).
                KeyCode::Char('b') => self.open_file_browser(),
                _ => {}
            }
            return Ok(());
        }

        // Handle board navigation
        match key {
            KeyCode::Char('q') => self.state.should_quit = true,
            KeyCode::Char('e') => {
                // Toggle sidebar visibility
                self.state.sidebar_visible = !self.state.sidebar_visible;
                if self.state.sidebar_visible {
                    self.refresh_projects()?;
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                // Move to sidebar only if visible AND in first column (Backlog)
                if self.state.sidebar_visible && self.state.board.selected_column == 0 {
                    self.state.sidebar_focused = true;
                    self.refresh_projects()?;
                } else {
                    self.state.board.move_left();
                }
            }
            KeyCode::Char('l') | KeyCode::Right => self.state.board.move_right(),
            KeyCode::Char('j') | KeyCode::Down => self.state.board.move_down(),
            KeyCode::Char('k') | KeyCode::Up => self.state.board.move_up(),
            KeyCode::PageDown => self
                .state
                .board
                .page_down(self.state.board_page_rows.get()),
            KeyCode::PageUp => self.state.board.page_up(self.state.board_page_rows.get()),
            KeyCode::Home | KeyCode::Char('g') => self.state.board.move_first(),
            KeyCode::End | KeyCode::Char('G') => self.state.board.move_last(),
            KeyCode::Char('J') => self.shift_selected_task(crate::tui::board::Shift::Down)?,
            KeyCode::Char('K') => self.shift_selected_task(crate::tui::board::Shift::Up)?,
            // `=` is `+` without Shift on most layouts.
            KeyCode::Char('+') | KeyCode::Char('=') => self.change_selected_priority(true)?,
            KeyCode::Char('-') => self.change_selected_priority(false)?,
            KeyCode::Char('o') => {
                // New task
                self.state.wizard = Some(WizardState::creating());
                self.seed_wizard_lists();
            }
            KeyCode::Enter => {
                if let Some(task) = self.state.board.selected_task() {
                    if task.status == TaskStatus::Backlog && task.session_name.is_some() {
                        // Backlog task with active research session
                        if self.state.config.fullscreen_on_enter {
                            self.open_selected_task_fullscreen()?;
                        } else {
                            self.open_selected_task()?;
                        }
                    } else if task.status == TaskStatus::Backlog {
                        // Edit task
                        self.state.wizard =
                            Some(WizardState::editing(task.id.clone(), task.title.clone()));
                        self.seed_wizard_lists();
                    } else if task.session_name.is_some() {
                        // Open shell popup or fullscreen
                        if self.state.config.fullscreen_on_enter {
                            self.open_selected_task_fullscreen()?;
                        } else {
                            self.open_selected_task()?;
                        }
                    }
                }
            }
            KeyCode::Char('x') => self.delete_selected_task()?,
            KeyCode::Char('X') => self.archive_all_done()?,
            KeyCode::Char('d') => self.show_task_diff()?,
            KeyCode::Char('D') => self.show_dependency_graph()?,
            KeyCode::Char('b') => self.open_file_browser(),
            KeyCode::Char('W') => {
                // `W` and not `R`/`r`: those are start-research and resume.
                self.state.mobile_popup = Some(crate::tui::serve_control::MobilePopup::new());
            }
            KeyCode::Char('F') => self.start_repo_sync(),
            KeyCode::Char('m') => self.move_task_right()?,
            KeyCode::Char('M') => self.move_backlog_to_running()?,
            KeyCode::Char('s') => {
                if let Some(task) = self.state.board.selected_task() {
                    let task_id = task.id.clone();
                    self.start_epic_split(&task_id)?;
                }
            }
            KeyCode::Char('z') => {
                self.state.board.toggle_collapse();
            }
            KeyCode::Char('R') => self.research_key()?,
            KeyCode::Char('r') => {
                if let Some(task) = self.state.board.selected_task() {
                    let task_id = task.id.clone();
                    match task.status {
                        // Move Review task back to Running (for PR changes)
                        TaskStatus::Review => self.move_review_to_running(&task_id)?,
                        // Move Running task back to Planning
                        TaskStatus::Running => self.move_running_to_planning(&task_id)?,
                        _ => {}
                    }
                }
            }
            KeyCode::Char('p') => {
                // Cyclic: Review → Planning (next phase) — only when plugin is cyclic
                if let Some(task) = self.state.board.selected_task() {
                    if task.status == TaskStatus::Review {
                        let plugin = self.load_task_plugin(task);
                        if plugin.as_ref().is_some_and(|p| p.cyclic) {
                            let task_id = task.id.clone();
                            self.move_review_to_planning(&task_id)?;
                        }
                    }
                }
            }
            KeyCode::Char('/') => {
                // Open task search
                self.state.task_search = Some(TaskSearchState {
                    query: String::new(),
                    matches: self.task_matches(""),
                    selected: 0,
                });
            }
            KeyCode::Char('P') => {
                // Open plugin selection popup
                self.open_plugin_select_popup();
            }
            KeyCode::Char(',') => self.open_config_editor(),
            KeyCode::Char('?') => self.state.help_scroll = Some(0),
            KeyCode::Char('u') if self.state.update_available.is_some() => {
                self.open_update_popup();
            }
            KeyCode::Char('O') if self.state.flags.experimental => {
                // Toggle orchestrator agent (experimental)
                self.toggle_orchestrator()?;
            }
            _ => {}
        }
        Ok(())
    }

    /// `J`/`K`: move the selected card down/up within its cell, by swapping
    /// manual positions with its neighbour. Never crosses a priority level —
    /// the board sorts by priority first — and says so instead.
    fn shift_selected_task(&mut self, dir: crate::tui::board::Shift) -> Result<()> {
        use crate::tui::board::ShiftBlocked;
        let (moved, other) = match self.state.board.neighbour_in_cell(dir) {
            Ok((task, other)) => (task.id.clone(), other.id.clone()),
            Err(ShiftBlocked::PriorityBoundary(p)) => {
                let level = p.badge().unwrap_or("unprioritised");
                self.state.warning_message = Some((
                    format!("Change priority with + / - to move past a {level} task"),
                    Instant::now(),
                ));
                return Ok(());
            }
            Err(ShiftBlocked::NoCard | ShiftBlocked::Edge) => return Ok(()),
        };
        let Some(db) = self.state.db.as_mut() else {
            return Ok(());
        };
        db.swap_positions(&moved, &other)?;
        self.refresh_tasks()?;
        self.state.board.select_task_by_id(&moved);
        Ok(())
    }

    /// `+`/`-`: raise or lower the selected task's priority (the epic itself
    /// on a lane header). The card re-sorts; the cursor follows it.
    fn change_selected_priority(&mut self, raise: bool) -> Result<()> {
        let Some(task) = self.state.board.selected_task() else {
            return Ok(());
        };
        let (id, current) = (task.id.clone(), task.priority);
        let next = if raise { current.raise() } else { current.lower() };
        if next == current {
            return Ok(());
        }
        let Some(db) = self.state.db.as_ref() else {
            return Ok(());
        };
        db.set_priority(&id, next)?;
        self.refresh_tasks()?;
        self.state.board.select_task_by_id(&id);
        Ok(())
    }

    /// The wizard's state. Only reachable while it is open, which the key
    /// dispatch guarantees before routing anything here.
    fn wizard_mut(&mut self) -> &mut WizardState {
        self.state
            .wizard
            .as_mut()
            .expect("wizard handlers only run while the wizard is open")
    }

    /// Every key the wizard sees, whichever step it is on.
    ///
    /// The navigation keys are handled first and identically on all three
    /// steps — that is the whole point of one handler. Only what is left over
    /// is dispatched to the step.
    fn handle_wizard_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);

        // A dropdown on the prompt step owns its keys entirely, including Esc
        // and Enter — closing the picker must not also step the wizard back.
        if self.wizard_mut().step() == WizardStep::Prompt
            && (self.handle_task_ref_search_key(key)
                || self.handle_skill_search_key(key)
                || self.handle_file_search_key(key))
        {
            return Ok(());
        }

        // Before the validation clear below, so the repeats of a held Space do
        // not wipe a dictation error the moment it is shown.
        if self.handle_voice_key(key) {
            return Ok(());
        }

        // Any keystroke means the user is acting on the complaint, so it goes.
        self.wizard_mut().validation = None;

        // An open filter owns Esc the way a prompt dropdown does: closing the
        // filter must not take the wizard with it.
        if key.code == KeyCode::Esc {
            if let Some(list) = self.wizard_mut().current_list_mut() {
                if list.is_filtering() {
                    list.stop_filter();
                    list.settle();
                    return Ok(());
                }
            }
        }

        match key.code {
            // Save from anywhere, so a correction made on step one does not
            // require walking forward through the rest of the flow again.
            KeyCode::Char('s') if ctrl => {
                self.try_save_wizard()?;
                return Ok(());
            }
            // Esc leaves the wizard outright, from any step. Stepping back is
            // Shift+Tab / Ctrl+B below — one key that always means "get me out
            // of here" beats one whose effect depends on where you are.
            KeyCode::Esc => {
                self.cancel_wizard();
                return Ok(());
            }
            // Legacy terminals send BackTab; the Kitty protocol sends Tab with
            // SHIFT. Both mean the same thing.
            KeyCode::BackTab => {
                self.wizard_mut().back();
                return Ok(());
            }
            KeyCode::Tab
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::SHIFT) =>
            {
                self.wizard_mut().back();
                return Ok(());
            }
            KeyCode::Char('b') if ctrl => {
                self.wizard_mut().back();
                return Ok(());
            }
            _ => {}
        }

        match self.wizard_mut().step() {
            WizardStep::Title => self.handle_title_input(key),
            WizardStep::Epic
            | WizardStep::Repo
            | WizardStep::Agent
            | WizardStep::Profile
            | WizardStep::Plugin => self.handle_list_step_key(key),
            WizardStep::Prompt => self.handle_prompt_input(key),
        }
    }

    fn handle_title_input(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Enter => self.advance_wizard()?,
            // Motion, deletion and ordinary characters are the same in every
            // text field; only the keys above mean something particular here.
            _ => {
                self.wizard_mut().title.handle_edit_key(key);
            }
        }
        Ok(())
    }

    /// Keys on the agent and plugin steps. Both are pick-one-from-a-list, so
    /// they share a handler.
    ///
    /// `/` starts a filter, and while one is open ordinary characters go to it
    /// — which is why navigation there is arrows and `C-n`/`C-p` rather than
    /// `j`/`k`. Without the filter open, `j`/`k` navigate as usual.
    fn handle_list_step_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);
        if key.code == KeyCode::Enter {
            return self.advance_wizard();
        }
        let Some(list) = self.wizard_mut().current_list_mut() else {
            return Ok(());
        };

        if list.is_filtering() {
            match key.code {
                KeyCode::Down => list.select_next(),
                KeyCode::Up => list.select_prev(),
                KeyCode::Char('n') if ctrl => list.select_next(),
                KeyCode::Char('p') if ctrl => list.select_prev(),
                KeyCode::Tab => list.cycle(),
                _ => {
                    let filter = list.filter.as_mut().expect("filtering");
                    if filter.handle_edit_key(key) {
                        // Backspacing the filter away is how you leave it, so
                        // the whole list comes back rather than the step
                        // staying in a mode with nothing typed.
                        if filter.is_empty() && key.code == KeyCode::Backspace {
                            list.stop_filter();
                        }
                        list.settle();
                    }
                }
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('/') => list.start_filter(),
            KeyCode::Char('j') | KeyCode::Down => list.select_next(),
            KeyCode::Char('k') | KeyCode::Up => list.select_prev(),
            KeyCode::Char('n') if ctrl => list.select_next(),
            KeyCode::Char('p') if ctrl => list.select_prev(),
            KeyCode::Tab => list.cycle(),
            _ => {}
        }
        Ok(())
    }

    /// Move to the next step, seeding it if this is the first time through, or
    /// save when there is no next step.
    fn advance_wizard(&mut self) -> Result<()> {
        if self.wizard_mut().step() == WizardStep::Title {
            // Nothing downstream can proceed without a title, so refuse here
            // rather than letting the user reach the last step and be told.
            if let Some(problem) = self.title_problem() {
                self.wizard_mut().validation = Some(problem);
                return Ok(());
            }
        }
        // The plugin list is filtered by the agent the task will run on, so a
        // change on the agent step has to rebuild it — otherwise the user is
        // offered plugins their agent does not support.
        if self.wizard_mut().step() == WizardStep::Agent {
            self.reseed_plugins_for_agent();
        }
        // "No repo" is offered only to an epic, and an epic's repository is
        // the default for a task filed under it: both follow the epic step.
        if self.wizard_mut().step() == WizardStep::Epic {
            self.seed_repo_step();
        }
        if self.wizard_mut().step() == WizardStep::Repo {
            if let Some(problem) = self.repo_problem() {
                self.wizard_mut().validation = Some(problem);
                return Ok(());
            }
        }
        if !self.wizard_mut().advance() {
            return self.try_save_wizard();
        }
        if self.wizard_mut().step() == WizardStep::Prompt {
            self.seed_prompt_step();
        }
        Ok(())
    }

    /// Save if the wizard has what it needs, and say why not if it does not.
    ///
    /// A silent refusal reads as a broken key rather than a rejected input, so
    /// every path out of here either saves or explains itself.
    /// What is wrong with the title, if anything.
    ///
    /// One function so `Enter` on the title step and `Ctrl+S` from anywhere
    /// refuse for the same reasons and say the same thing.
    fn title_problem(&self) -> Option<String> {
        let wizard = self.state.wizard.as_ref()?;
        let title = wizard.title.as_str().trim();
        if title.is_empty() {
            return Some("A title is required.".to_string());
        }
        if title.chars().count() > MAX_TASK_TITLE_CHARS {
            return Some(format!(
                "Title is {} characters; the limit is {MAX_TASK_TITLE_CHARS}.",
                title.chars().count()
            ));
        }
        // A duplicate is legal but almost never intended, and the board shows
        // titles alone — two identical cards are indistinguishable.
        let editing = wizard.editing_task_id.as_deref();
        let clash = self
            .state
            .board
            .tasks
            .iter()
            .any(|t| Some(t.id.as_str()) != editing && t.title.trim() == title);
        if clash {
            return Some(format!("Another task is already called \"{title}\"."));
        }
        None
    }

    fn try_save_wizard(&mut self) -> Result<()> {
        // The plugin list is filtered by the agent; saving from the agent step
        // itself would otherwise store a plugin that agent does not support.
        self.reseed_plugins_for_agent();
        self.seed_repo_step();
        if let Some(problem) = self.title_problem() {
            let wizard = self.wizard_mut();
            // Send the user where the problem is, not where the key was pressed.
            // `back` clears the message on the way, so it is set afterwards.
            while wizard.step() != WizardStep::Title && wizard.back() {}
            wizard.validation = Some(problem);
            return Ok(());
        }
        if let Some(problem) = self.repo_problem() {
            let wizard = self.wizard_mut();
            let target = if wizard.offers_repo() {
                WizardStep::Repo
            } else {
                WizardStep::Title
            };
            while wizard.step() != target && wizard.back() {}
            wizard.validation = Some(problem);
            return Ok(());
        }
        self.save_task()?;
        self.cancel_wizard();
        Ok(())
    }

    /// The wizard's prompt field.
    ///
    /// The dropdown handlers below only run while the prompt step is open, so a
    /// missing wizard there is a routing bug rather than a state to handle.
    fn prompt_mut(&mut self) -> &mut TextInput {
        &mut self
            .state
            .wizard
            .as_mut()
            .expect("prompt handlers only run while the wizard is open")
            .prompt
    }

    /// Splice `replacement` over the trigger character and the pattern typed
    /// after it, keeping whatever follows.
    ///
    /// All three dropdowns commit and cancel this way; only the text differs.
    /// The caret lands at the end of the inserted text rather than the end of
    /// the line, which is what lets the user keep typing mid-sentence.
    fn splice_search_region(&mut self, start: usize, pattern_len: usize, replacement: &str) {
        let prompt = self.prompt_mut();
        // +1 for the trigger character itself.
        let end = (start + 1 + pattern_len).min(prompt.buffer.len());
        let start = start.min(prompt.buffer.len());
        let suffix = prompt.buffer[end..].to_string();
        prompt.buffer.truncate(start);
        prompt.buffer.push_str(replacement);
        prompt.cursor = prompt.buffer.len();
        prompt.buffer.push_str(&suffix);
    }

    /// Keys belonging to the `!` task-reference dropdown. `false` when it is
    /// not open, so the caller falls through to the ordinary prompt handling.
    ///
    /// The dropdown state is **taken out** for the duration: every arm needs it
    /// alongside the wizard's prompt field, and several also call back into
    /// `self` to refresh the match list, which a held borrow would not allow.
    fn handle_task_ref_search_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        let Some(mut search) = self.state.task_ref_search.take() else {
            return false;
        };
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(crossterm::event::KeyModifiers::ALT);
        let mut keep_open = true;
        let mut refresh = false;

        match key.code {
            KeyCode::Esc => {
                self.splice_search_region(search.start_pos, search.pattern.len(), "");
                keep_open = false;
            }
            KeyCode::Enter | KeyCode::Tab => {
                if let Some((task_id, title, _status)) =
                    search.matches.get(search.selected).cloned()
                {
                    let ref_text = format!("![{}]", title);
                    self.splice_search_region(search.start_pos, search.pattern.len(), &ref_text);
                    let wizard = self.wizard_mut();
                    wizard.highlighted_references.insert(ref_text);
                    wizard.referenced_task_ids.insert(task_id);
                }
                keep_open = false;
            }
            KeyCode::Up => search.select_prev(),
            KeyCode::Down => search.select_next(),
            KeyCode::Char('k') | KeyCode::Char('p') if ctrl => search.select_prev(),
            KeyCode::Char('j') | KeyCode::Char('n') if ctrl => search.select_next(),
            KeyCode::Backspace => {
                if search.pattern.is_empty() {
                    // Nothing typed yet: backspace removes the `!` and closes.
                    self.prompt_mut().backspace();
                    keep_open = false;
                } else {
                    search.pattern.pop();
                    self.prompt_mut().backspace();
                    refresh = true;
                }
            }
            // A chord the picker did not claim is not text: `Ctrl+X` must not
            // reach the pattern, and `Ctrl+J` means newline once the picker is
            // closed.
            KeyCode::Char(c) if !ctrl && !alt => {
                search.pattern.push(c);
                self.prompt_mut().insert_char(c);
                refresh = true;
            }
            _ => {}
        }

        if keep_open {
            if refresh {
                search.matches = self.get_all_task_matches(&search.pattern);
                search.selected = 0;
            }
            self.state.task_ref_search = Some(search);
        }
        true
    }

    /// Keys belonging to the `/` skill dropdown. See
    /// `handle_task_ref_search_key` for why the state is taken out.
    fn handle_skill_search_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        let Some(mut search) = self.state.skill_search.take() else {
            return false;
        };
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(crossterm::event::KeyModifiers::ALT);
        let mut keep_open = true;
        let mut refresh = false;

        match key.code {
            KeyCode::Esc => {
                self.splice_search_region(search.start_pos, search.pattern.len(), "");
                keep_open = false;
            }
            KeyCode::Enter | KeyCode::Tab => {
                if let Some(entry) = search.matches.get(search.selected).cloned() {
                    self.splice_search_region(
                        search.start_pos,
                        search.pattern.len(),
                        &entry.command,
                    );
                    self.wizard_mut()
                        .highlighted_references
                        .insert(entry.command);
                }
                keep_open = false;
            }
            KeyCode::Up => search.select_prev(),
            KeyCode::Down => search.select_next(),
            KeyCode::Char('k') | KeyCode::Char('p') if ctrl => search.select_prev(),
            KeyCode::Char('j') | KeyCode::Char('n') if ctrl => search.select_next(),
            KeyCode::Backspace => {
                if search.pattern.is_empty() {
                    self.prompt_mut().backspace();
                    keep_open = false;
                } else {
                    search.pattern.pop();
                    self.prompt_mut().backspace();
                    refresh = true;
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                search.pattern.push(c);
                self.prompt_mut().insert_char(c);
                refresh = true;
            }
            _ => {}
        }

        if keep_open {
            self.state.skill_search = Some(search);
            if refresh {
                self.update_skill_search_matches();
            }
        }
        true
    }

    /// Keys belonging to the `#` / `@` file dropdown. See
    /// `handle_task_ref_search_key` for why the state is taken out.
    fn handle_file_search_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        let Some(mut search) = self.state.file_search.take() else {
            return false;
        };
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(crossterm::event::KeyModifiers::ALT);
        let mut keep_open = true;
        let mut refresh = false;

        match key.code {
            // Unlike the other two, Esc leaves the typed text in place — the
            // `#` was a real character the user may have meant.
            KeyCode::Esc => keep_open = false,
            KeyCode::Enter | KeyCode::Tab => {
                if let Some(selected_file) = search.matches.get(search.selected).cloned() {
                    self.splice_search_region(
                        search.start_pos,
                        search.pattern.len(),
                        &selected_file,
                    );
                    self.wizard_mut()
                        .highlighted_references
                        .insert(selected_file);
                }
                keep_open = false;
            }
            KeyCode::Up => search.select_prev(),
            KeyCode::Down => search.select_next(),
            KeyCode::Char('k') | KeyCode::Char('p') if ctrl => search.select_prev(),
            KeyCode::Char('j') | KeyCode::Char('n') if ctrl => search.select_next(),
            KeyCode::Backspace => {
                if search.pattern.is_empty() {
                    self.prompt_mut().backspace();
                    keep_open = false;
                } else {
                    search.pattern.pop();
                    self.prompt_mut().backspace();
                    refresh = true;
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                search.pattern.push(c);
                self.prompt_mut().insert_char(c);
                refresh = true;
            }
            _ => {}
        }

        if keep_open {
            self.state.file_search = Some(search);
            if refresh {
                self.update_file_search_matches();
            }
        }
        true
    }

    /// Keys on the wizard's prompt step, once no dropdown has claimed them.
    fn handle_prompt_input(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        match key.code {
            // Two chords that need no negotiation from the terminal, beside
            // the `\`+Enter escape below:
            //
            // - `Ctrl+J` always works: in raw mode crossterm parses 0x0A as
            //   Ctrl+J rather than as Enter.
            // - `Alt+Enter` arrives as ESC then CR on most terminals, though
            //   macOS Terminal and iTerm2 only send it once Option is
            //   configured as Meta.
            //
            // `Shift+Enter` is deliberately absent: a terminal sends a bare CR
            // for both it and Enter unless the Kitty keyboard protocol is
            // negotiated, so the binding would fire almost never and read as
            // "save" the rest of the time. See `with_ops`.
            KeyCode::Char('j')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                self.prompt_mut().insert_char('\n');
            }
            KeyCode::Enter if key.modifiers.contains(crossterm::event::KeyModifiers::ALT) => {
                self.prompt_mut().insert_char('\n');
            }
            KeyCode::Enter => {
                // A trailing backslash is the line-continuation escape.
                if self.prompt_mut().buffer.ends_with('\\') {
                    let prompt = self.prompt_mut();
                    prompt.buffer.pop();
                    prompt.buffer.push('\n');
                    prompt.cursor = prompt.buffer.len();
                } else {
                    self.try_save_wizard()?;
                }
            }
            KeyCode::Char('#') | KeyCode::Char('@') => {
                let trigger = if let KeyCode::Char(c) = key.code {
                    c
                } else {
                    '#'
                };
                let start_pos = self.prompt_mut().cursor;
                self.prompt_mut().insert_char(trigger);
                self.state.file_search = Some(FileSearchState {
                    pattern: String::new(),
                    matches: vec![],
                    selected: 0,
                    start_pos,
                });
                self.update_file_search_matches();
            }
            KeyCode::Char('/') if self.prompt_at_word_start() => {
                let start_pos = self.prompt_mut().cursor;
                self.prompt_mut().insert_char('/');

                // In the syntax of the agent the task will run on, which the
                // wizard's agent step may have changed.
                let skill_agent = self
                    .state
                    .wizard
                    .as_ref()
                    .and_then(|w| w.agent_name())
                    .unwrap_or(self.state.config.default_agent.as_str())
                    .to_string();

                // Start with bundled skills (always available, no filesystem needed)
                let mut seen = std::collections::HashSet::new();
                let mut all_skills: Vec<SkillEntry> =
                    skills::enumerate_available_skills(&skill_agent)
                        .into_iter()
                        .map(|(command, description)| {
                            seen.insert(command.clone());
                            SkillEntry {
                                command,
                                description,
                            }
                        })
                        .collect();

                // Merge filesystem-discovered skills (project root), dedup by command
                if let Some(ref project_path) = self.state.project_path {
                    for (command, description) in
                        skills::scan_agent_skills(&skill_agent, project_path)
                    {
                        if seen.insert(command.clone()) {
                            all_skills.push(SkillEntry {
                                command,
                                description,
                            });
                        }
                    }
                }

                self.state.skill_search = Some(SkillSearchState {
                    pattern: String::new(),
                    matches: all_skills.clone(),
                    all_skills,
                    selected: 0,
                    start_pos,
                });
            }
            KeyCode::Char('!') if self.prompt_at_word_start() => {
                let start_pos = self.prompt_mut().cursor;
                self.prompt_mut().insert_char('!');

                let matches = self.get_all_task_matches("");
                self.state.task_ref_search = Some(TaskRefSearchState {
                    pattern: String::new(),
                    matches,
                    selected: 0,
                    start_pos,
                });
            }
            // Everything the trigger guards above declined — including a `/`
            // mid-word, which must arrive as ordinary text — plus all motion
            // and deletion. See `tui::text_input`.
            _ => {
                self.prompt_mut().handle_edit_key(key);
            }
        }
        Ok(())
    }

    /// Whether the caret sits where `/` and `!` open their pickers: at the very
    /// start, or just after a space or newline. Mid-word they are ordinary
    /// characters — a path like `src/main.rs` must not open the skill list.
    fn prompt_at_word_start(&self) -> bool {
        let Some(wizard) = self.state.wizard.as_ref() else {
            return false;
        };
        let cursor = wizard.prompt.cursor;
        if cursor == 0 {
            return true;
        }
        matches!(
            wizard.prompt.buffer.as_bytes().get(cursor - 1),
            Some(&b'\n') | Some(&b' ')
        )
    }

    fn update_file_search_matches(&mut self) {
        let Some(root) = self.file_search_root() else {
            return;
        };
        if let Some(ref mut search) = self.state.file_search {
            let pattern = &search.pattern;
            search.matches = fuzzy_find_files(&root, pattern, 10, self.state.git_ops.as_ref());
            search.selected = 0;
        }
    }

    fn update_skill_search_matches(&mut self) {
        if let Some(ref mut search) = self.state.skill_search {
            let pattern = search.pattern.to_lowercase();
            if pattern.is_empty() {
                search.matches = search.all_skills.clone();
            } else {
                let mut scored: Vec<_> = search
                    .all_skills
                    .iter()
                    .filter_map(|entry| {
                        let cmd_score = fuzzy_score(&entry.command.to_lowercase(), &pattern);
                        let desc_score = fuzzy_score(&entry.description.to_lowercase(), &pattern);
                        let score = std::cmp::max(cmd_score, desc_score);
                        if score > 0 {
                            Some((entry.clone(), score))
                        } else {
                            None
                        }
                    })
                    .collect();
                scored.sort_by_key(|a| std::cmp::Reverse(a.1));
                search.matches = scored.into_iter().take(10).map(|(e, _)| e).collect();
            }
            search.selected = 0;
        }
    }

    fn save_task(&mut self) -> Result<()> {
        let Some(wizard) = self.state.wizard.as_ref() else {
            return Ok(());
        };
        let Some(db) = self.state.db.as_ref() else {
            return Ok(());
        };
        // The agent step's pick when it offered one, else the configured
        // default. Stored as `Task::base_agent`, which every later phase
        // without its own `[agents]` entry resolves to.
        let agent = wizard
            .agent_name()
            .map(str::to_string)
            .unwrap_or_else(|| self.state.config.default_agent.clone());
        let makes_epic = wizard.makes_epic();
        let parent_id = wizard.parent_epic_id().map(str::to_string);
        let kind = if makes_epic {
            crate::db::TaskKind::Epic
        } else {
            crate::db::TaskKind::Task
        };
        let plugin = if makes_epic {
            Some(crate::core::actions::EPIC_PLUGIN.to_string())
        } else {
            wizard.plugin_name().map(str::to_string)
        };
        // The epic step was offered only where the task may still change what
        // it is; elsewhere its seeded value is the stored one, unchanged.
        let epic_step_offered = wizard.steps().contains(&WizardStep::Epic);
        // Likewise the repo: stored only where it could still be chosen.
        // An edit changes the repository only through a step the user saw: a
        // hidden step's pick is a default, and saving it would silently move
        // the task to another repository (or clear it) when its own is gone.
        let repo_decided = self.state.workspace.is_some()
            && (wizard.offers_repo() || wizard.editing_task_id.is_none());
        let repo_path = wizard.repo_rel().map(str::to_string);
        let profile_decided = wizard.offers_profile();
        let profile = wizard.profile_name().map(str::to_string);
        let refs = if wizard.referenced_task_ids.is_empty() {
            None
        } else {
            Some(
                wizard
                    .referenced_task_ids
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(","),
            )
        };
        // `can_save` has already rejected a blank title, so trimming here only
        // strips the padding a real one may have picked up.
        let title = wizard.title.as_str().trim().to_string();
        let description = if wizard.prompt.is_empty() {
            None
        } else {
            Some(wizard.prompt.buffer.clone())
        };

        match wizard.editing_task_id.clone() {
            Some(task_id) => {
                if let Some(mut task) = db.get_task(&task_id)? {
                    task.title = title;
                    task.description = description;
                    task.base_agent = Some(agent.clone());
                    // A research window keeps running the agent it was launched
                    // with; `agent` must keep naming it, so the next phase sees the
                    // difference and switches.
                    if task.session_name.is_none() {
                        task.agent = agent;
                    }
                    task.plugin = plugin;
                    task.referenced_tasks = refs;
                    if epic_step_offered {
                        task.kind = kind;
                        task.parent_id = parent_id;
                    }
                    if repo_decided {
                        task.repo_path = repo_path;
                    }
                    if profile_decided {
                        task.profile = profile;
                    }
                    task.updated_at = chrono::Utc::now();
                    db.update_task(&task)?;
                }
            }
            None => {
                let project_id = self.state.project_name.clone();
                let mut task = Task::new(&title, agent, project_id);
                task.description = description;
                task.plugin = plugin;
                task.referenced_tasks = refs;
                task.kind = kind;
                task.parent_id = parent_id;
                task.repo_path = repo_path;
                if profile_decided {
                    task.profile = profile;
                }
                // Task starts in Backlog without tmux window.
                // No orchestrator notification — it only manages Planning/Running.
                db.create_task(&task)?;
            }
        }
        self.refresh_tasks()
    }

    /// On a first launch, ask which agent to use in the editor that owns that
    /// question rather than in a menu of its own.
    ///
    /// A no-op on every other launch, so the caller does not have to check.
    fn open_first_run_editor(&mut self) {
        if !self.state.flags.first_run {
            return;
        }
        self.open_config_editor();
        if let Some(editor) = self.state.config_editor.as_mut() {
            editor.focus(super::config_editor::FieldId::DefaultAgent);
            // Kept shorter than the footer, which is what sets the box width.
            editor.status = Some("Welcome — pick your default agent.".to_string());
        }
    }

    /// Fill both list steps as soon as the wizard opens.
    ///
    /// Done here rather than on the first `Enter` so the breadcrumb shows the
    /// real flow from the first frame — otherwise it reads "Title › Prompt"
    /// and then grows two steps once you commit to a title.
    fn seed_wizard_lists(&mut self) {
        self.seed_epic_step();
        self.seed_repo_step();
        self.seed_agent_step();
        self.seed_profile_step();
        self.seed_plugin_step();
    }

    /// Build the epic list: no epic, "this task is an epic", then every open
    /// epic. Offered on create, and on edit only while the task could still
    /// change what it is — in Backlog with no session, and not an epic that
    /// already has children.
    ///
    /// A new task opens on the lane the cursor is in, so `o` inside an epic's
    /// lane files the task under that epic.
    fn seed_epic_step(&mut self) {
        if !self.wizard_mut().epic.take_seed() {
            return;
        }
        let editing = self
            .wizard_mut()
            .editing_task_id
            .clone()
            .and_then(|id| self.state.board.tasks.iter().find(|t| t.id == id).cloned());
        let offer = match &editing {
            None => true,
            Some(task) => {
                let has_children = self
                    .state
                    .board
                    .tasks
                    .iter()
                    .any(|t| t.parent_id.as_deref() == Some(task.id.as_str()));
                task.status == TaskStatus::Backlog
                    && task.session_name.is_none()
                    && !(task.is_epic() && has_children)
            }
        };
        let current = match &editing {
            Some(task) if task.is_epic() => super::wizard::THIS_IS_AN_EPIC.to_string(),
            Some(task) => task.parent_id.clone().unwrap_or_default(),
            None => self.state.board.selected_lane.clone().unwrap_or_default(),
        };
        let mut options = vec![
            PickOption::new("", "No epic", "A task on its own", current.is_empty()),
            PickOption::new(
                super::wizard::THIS_IS_AN_EPIC,
                "This task is an epic",
                "Research it, then split it into child tasks",
                current == super::wizard::THIS_IS_AN_EPIC,
            ),
        ];
        for epic in self.state.board.tasks.iter().filter(|t| {
            t.is_epic()
                && t.status != TaskStatus::Done
                && editing.as_ref().is_none_or(|e| e.id != t.id)
        }) {
            options.push(PickOption::new(
                &epic.id,
                &format!("\u{25c6} {}", epic.title),
                "File the task under this epic",
                current == epic.id,
            ));
        }
        let selected = options.iter().position(|o| o.active).unwrap_or(0);
        let wizard = self.wizard_mut();
        wizard.epic.options = options;
        wizard.epic.selected = selected;
        wizard.set_optional_step(WizardStep::Epic, offer);
    }

    /// Build the repo list on a workspace board: its repositories, plus "no
    /// repo" when the task is an epic (a plain task's git work needs a
    /// repository). Offered on create, and on edit only for a Backlog task with
    /// no session — a worktree already cut from one repository cannot move.
    ///
    /// Default, in order: the task's stored repo, the chosen epic's repo, the
    /// sidebar's repo filter, the first repository.
    fn seed_repo_step(&mut self) {
        let Some(ws) = self.state.workspace.clone() else {
            self.wizard_mut().set_optional_step(WizardStep::Repo, false);
            return;
        };
        let editing = self
            .wizard_mut()
            .editing_task_id
            .clone()
            .and_then(|id| self.state.board.tasks.iter().find(|t| t.id == id).cloned());
        let offer = editing
            .as_ref()
            .is_none_or(|t| t.status == TaskStatus::Backlog && t.session_name.is_none());
        let wizard = self.wizard_mut();
        let makes_epic = wizard.makes_epic();
        let previous = if wizard.repo.take_seed() {
            None
        } else {
            wizard.repo.selected_option().map(|o| o.name.clone())
        };
        let parent_epic = wizard.parent_epic_id().map(str::to_string);
        let epic_repo = parent_epic.and_then(|id| {
            self.state
                .board
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.repo_path.clone())
        });
        let wanted = previous
            .or_else(|| editing.as_ref().map(|t| t.repo_path.clone().unwrap_or_default()))
            .or(epic_repo)
            .or_else(|| self.state.repo_filter.clone());
        let mut options: Vec<PickOption> = ws
            .repos
            .iter()
            .map(|r| PickOption::new(&r.rel, &r.name, &r.rel, false))
            .collect();
        if makes_epic {
            options.push(PickOption::new(
                super::wizard::NO_REPO,
                "Workspace (no repo)",
                "Research across every repository",
                false,
            ));
        }
        let selected = wanted
            .and_then(|w| options.iter().position(|o| o.name == w))
            .unwrap_or(0);
        // A single option is no choice — unless an edited task's stored repo is
        // not among the options (removed from the workspace, or never set),
        // where the step is the only way to give it a valid one.
        let stored_missing = editing.as_ref().is_some_and(|t| {
            let stored = t.repo_path.clone().unwrap_or_default();
            !options.iter().any(|o| o.name == stored)
        });
        let offer = offer && !options.is_empty() && (options.len() > 1 || stored_missing);
        let wizard = self.wizard_mut();
        wizard.repo.options = options;
        wizard.repo.selected = selected;
        wizard.set_optional_step(WizardStep::Repo, offer);
    }

    /// What is wrong with the repo pick, if anything: in a workspace a plain
    /// task needs a repository for its worktree.
    fn repo_problem(&self) -> Option<String> {
        let wizard = self.state.wizard.as_ref()?;
        let ws = self.state.workspace.as_ref()?;
        let decided_here = wizard.offers_repo() || !wizard.is_editing();
        if !decided_here || wizard.makes_epic() || wizard.repo_rel().is_some() {
            return None;
        }
        Some(if ws.repos.is_empty() {
            "This workspace has no git repositories for the task to run in.".to_string()
        } else {
            "Pick the repository this task runs in.".to_string()
        })
    }

    /// The directory `#`/`@` file search lists: the wizard's repository on a
    /// workspace board, else the board root.
    fn file_search_root(&self) -> Option<PathBuf> {
        let board = self.state.project_path.clone()?;
        let rel = self.state.wizard.as_ref().and_then(|w| w.repo_rel());
        Some(match (&self.state.workspace, rel) {
            (Some(_), Some(rel)) => board.join(rel),
            _ => board,
        })
    }

    /// Rebuild the plugin list when the agent it was filtered by has changed.
    ///
    /// Keeps the user's pick when that plugin survives the new filter, because
    /// switching agent is not a decision about the plugin.
    fn reseed_plugins_for_agent(&mut self) {
        let agent = self.wizard_mut().agent_name().map(str::to_string);
        if agent.as_deref() == self.state.plugins_filtered_for.as_deref() {
            return;
        }
        let previous = self
            .wizard_mut()
            .plugin
            .selected_option()
            .map(|o| o.name.clone());
        self.wizard_mut().plugin = super::wizard::ListPick::default();
        self.seed_plugin_step();
        if let Some(name) = previous {
            let wizard = self.wizard_mut();
            if let Some(index) = wizard.plugin.options.iter().position(|o| o.name == name) {
                wizard.plugin.selected = index;
            }
        }
    }

    /// Build the agent list and decide whether the step is worth showing.
    ///
    /// The choice is per task: `Task::agent` is a database field, and before
    /// this the only way to run one task on a different agent was to edit the
    /// config, start it, and edit back.
    fn seed_agent_step(&mut self) {
        if !self.wizard_mut().agent.take_seed() {
            return;
        }
        let default_agent = self.state.config.default_agent.clone();
        // Editing opens on whatever the task already runs on, which need not be
        // the project default.
        let current = self
            .wizard_mut()
            .editing_task_id
            .clone()
            .and_then(|id| {
                self.state
                    .db
                    .as_ref()
                    .and_then(|db| db.get_task(&id).ok().flatten())
            })
            .map(|t| t.base_agent.unwrap_or(t.agent))
            .unwrap_or_else(|| default_agent.clone());

        let options: Vec<PickOption> = self
            .state
            .available_agents
            .iter()
            .map(|agent| {
                PickOption::new(
                    &agent.name,
                    &agent.name,
                    &agent.description,
                    agent.name == current,
                )
            })
            .collect();

        let selected = options.iter().position(|o| o.active).unwrap_or(0);
        let offer_step = options.len() > 1;
        let wizard = self.wizard_mut();
        wizard.agent.options = options;
        wizard.agent.selected = selected;
        wizard.set_optional_step(WizardStep::Agent, offer_step);
    }

    /// Build the profile list: the board's default first, then every profile
    /// the global config defines. Offered only when at least one is defined,
    /// on create and on edit while the task has no session — an agent resumes
    /// from its profile's session store, so a started task stays where it is.
    fn seed_profile_step(&mut self) {
        if !self.wizard_mut().profile.take_seed() {
            return;
        }
        let editing = self
            .wizard_mut()
            .editing_task_id
            .clone()
            .and_then(|id| self.state.board.tasks.iter().find(|t| t.id == id).cloned());
        let stored = editing.as_ref().and_then(|t| t.profile.clone());
        let config = &self.state.config;
        let board = config.default_profile.as_deref().unwrap_or("agents' own accounts");
        // On a workspace a repository may name its own default; the repo is
        // picked on an earlier step, so the label names both.
        let (default_label, default_help) = if self.state.workspace.is_some() {
            (
                format!("Default (repo's, else {board})"),
                "Follow the repo's default_profile, else the board's",
            )
        } else {
            (format!("Board default ({board})"), "Follow the board's default_profile")
        };
        let mut options = vec![PickOption::new(
            "",
            &default_label,
            default_help,
            stored.is_none(),
        )];
        for (name, dirs) in &config.profiles {
            let agents = dirs.keys().cloned().collect::<Vec<_>>().join(", ");
            options.push(PickOption::new(
                name,
                name,
                &agents,
                stored.as_deref() == Some(name.as_str()),
            ));
        }
        let selected = options.iter().position(|o| o.active).unwrap_or(0);
        let offer = !config.profiles.is_empty()
            && editing.as_ref().is_none_or(|t| t.session_name.is_none());
        let wizard = self.wizard_mut();
        wizard.profile.options = options;
        wizard.profile.selected = selected;
        wizard.set_optional_step(WizardStep::Profile, offer);
    }

    /// Build the plugin list and decide whether the step is worth showing.
    ///
    /// Runs once per wizard: re-entering the title step and advancing again
    /// must not rebuild the list, or the user's pick resets to the project
    /// default they just chose against.
    fn seed_plugin_step(&mut self) {
        if !self.wizard_mut().plugin.take_seed() {
            return;
        }
        // With no detected agents there is no compatibility to filter on and
        // nothing meaningful to choose between.
        if self.state.available_agents.is_empty() {
            self.wizard_mut()
                .set_optional_step(WizardStep::Plugin, false);
            return;
        }

        let editing = self.wizard_mut().editing_task_id.clone();
        let current = match editing {
            Some(task_id) => self
                .state
                .db
                .as_ref()
                .and_then(|db| db.get_task(&task_id).ok().flatten())
                .and_then(|t| t.plugin.clone())
                .or_else(|| self.state.config.workflow_plugin.clone())
                .unwrap_or_else(|| "agtx".to_string()),
            None => self
                .state
                .config
                .workflow_plugin
                .as_deref()
                .unwrap_or("agtx")
                .to_string(),
        };

        // Filtered against the agent the *task* will run on, which the agent
        // step may just have changed — a plugin that does not support it should
        // not be offered.
        let selected_agent_name = self
            .wizard_mut()
            .agent_name()
            .map(str::to_string)
            .unwrap_or_else(|| self.state.config.default_agent.clone());

        let mut options = vec![PickOption::new(
            "agtx",
            "agtx",
            "Built-in workflow with skills and prompts",
            current == "agtx",
        )];
        for (name, desc, content) in skills::BUNDLED_PLUGINS {
            if *name == "agtx" {
                continue;
            }
            // Filter by agent compatibility
            if let Ok(plugin) = toml::from_str::<WorkflowPlugin>(content) {
                if !plugin.supports_agent(&selected_agent_name) {
                    continue;
                }
            }
            options.push(PickOption::new(name, name, desc, current == *name));
        }
        for custom in skills::discover_custom_plugins(self.state.project_path.as_deref()) {
            if !custom.plugin.supports_agent(&selected_agent_name) {
                continue;
            }
            let active = current == custom.name;
            options.push(PickOption::new(
                &custom.name,
                &custom.name,
                &custom.description,
                active,
            ));
        }
        let selected = options.iter().position(|o| o.active).unwrap_or(0);
        let offer_step = options.len() > 1;
        self.state.plugins_filtered_for = Some(selected_agent_name);
        let wizard = self.wizard_mut();
        wizard.plugin.options = options;
        wizard.plugin.selected = selected;
        wizard.set_optional_step(WizardStep::Plugin, offer_step);
    }

    /// Load an edited task's existing prompt and references.
    ///
    /// Runs once per wizard, for the same reason as `seed_plugin_step` and with
    /// worse consequences: reloading from the database on the way forward would
    /// throw away every edit made before the user stepped back.
    fn seed_prompt_step(&mut self) {
        if !self.wizard_mut().take_prompt_seed() {
            return;
        }
        let Some(task_id) = self.wizard_mut().editing_task_id.clone() else {
            return;
        };
        let existing = self
            .state
            .db
            .as_ref()
            .and_then(|db| db.get_task(&task_id).ok().flatten());
        let wizard = self.wizard_mut();
        match existing {
            Some(task) => {
                wizard.prompt.set_text(task.description.unwrap_or_default());
                wizard.referenced_task_ids = task
                    .referenced_tasks
                    .as_deref()
                    .map(|s| {
                        s.split(',')
                            .filter(|id| !id.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
            }
            None => wizard.prompt.clear(),
        }
    }

    /// Dictation keys on the title and prompt steps. Returns whether the key
    /// was consumed; an unconsumed key goes on to the field as usual.
    ///
    /// A Space is typed the moment it arrives unless it completes a hold, so
    /// typing never waits on the detector. See `voice::hold`.
    fn handle_voice_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        use crate::voice::hold::HoldEvent;
        use crossterm::event::KeyModifiers;

        let step = match self.state.wizard_step() {
            Some(step @ (WizardStep::Title | WizardStep::Prompt)) => step,
            _ => return false,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !self.state.config.voice.enabled {
            // Off is otherwise silent: Space is a space and nothing hints at
            // dictation. `C-r` has no other meaning in a text field, so it
            // says where the switch is. Space stays untouched.
            if key.code == KeyCode::Char('r') && ctrl {
                self.wizard_mut().validation = Some(
                    "Dictation is off — turn it on in the config editor (, → Voice).".to_string(),
                );
                return true;
            }
            return false;
        }
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let recording = matches!(
            self.state.voice,
            Some(VoiceSession {
                phase: VoicePhase::Recording(_),
                ..
            })
        );

        // Esc stops the dictation, not the wizard: a second Esc still closes.
        if key.code == KeyCode::Esc && self.state.voice.is_some() {
            self.cancel_voice();
            return true;
        }

        if key.code == KeyCode::Char('r') && ctrl {
            if recording {
                self.finish_voice();
            } else if self.state.voice.is_none() {
                self.start_voice(step, false);
            }
            return true;
        }

        let is_space = key.code == KeyCode::Char(' ') && !ctrl && !alt;
        if recording {
            if is_space {
                // Keeps the release timer of a held recording fed.
                self.state.voice_hold.on_space(Instant::now());
            }
            return true;
        }

        if !is_space {
            self.state.voice_hold.on_other_key();
            return false;
        }
        match self.state.voice_hold.on_space(Instant::now()) {
            HoldEvent::Typed => false,
            // A hold whose recording could not start, or that began while a
            // transcription was still running: its repeats type nothing.
            HoldEvent::Swallow => true,
            HoldEvent::Start { remove_spaces } => {
                let field = self.voice_field_mut(step);
                for _ in 0..remove_spaces {
                    if field.as_str()[..field.cursor].ends_with(' ') {
                        field.backspace();
                    }
                }
                if self.state.voice.is_none() {
                    self.start_voice(step, true);
                }
                true
            }
        }
    }

    fn voice_field_mut(&mut self, step: WizardStep) -> &mut TextInput {
        let wizard = self.wizard_mut();
        if step == WizardStep::Title {
            &mut wizard.title
        } else {
            &mut wizard.prompt
        }
    }

    fn start_voice(&mut self, field: WizardStep, held: bool) {
        match self.state.voice_engine.start(&self.state.config.voice) {
            Ok(recording) => {
                self.state.voice = Some(VoiceSession {
                    field,
                    held,
                    phase: VoicePhase::Recording(recording),
                });
            }
            Err(e) => {
                // A failed hold leaves the detector recording, so the rest of
                // its repeats are swallowed rather than typed as spaces and
                // retried every third one.
                if !held {
                    self.state.voice_hold.reset();
                }
                self.wizard_mut().validation = Some(format!("Dictation: {e:#}"));
            }
        }
    }

    /// Stop recording and transcribe on a thread of its own: stopping waits
    /// for the recorder to finalise its file, and a local model takes seconds.
    fn finish_voice(&mut self) {
        let Some(session) = self.state.voice.take() else {
            return;
        };
        let VoicePhase::Recording(recording) = session.phase else {
            self.state.voice = Some(session);
            return;
        };
        let config = self.state.config.voice.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(recording.finish(&config));
        });
        self.state.voice = Some(VoiceSession {
            phase: VoicePhase::Transcribing(rx),
            ..session
        });
    }

    /// Drop the dictation in progress. A recording is stopped and its audio
    /// deleted; a transcription still running finishes into a closed channel.
    ///
    /// The hold detector is left alone: if Space is still held, its repeats
    /// must keep being swallowed until the release, not typed.
    fn cancel_voice(&mut self) {
        if let Some(session) = self.state.voice.take() {
            if let VoicePhase::Recording(recording) = session.phase {
                recording.cancel();
            }
        }
    }

    /// End a held recording once its Space stops repeating. Returns whether
    /// anything on screen changed.
    fn poll_voice_release(&mut self, now: Instant) -> bool {
        if !self.state.voice_hold.released(now) {
            return false;
        }
        self.state.voice_hold.reset();
        let held_recording = matches!(
            self.state.voice,
            Some(VoiceSession {
                held: true,
                phase: VoicePhase::Recording(_),
                ..
            })
        );
        if held_recording {
            self.finish_voice();
        }
        true
    }

    /// Collect a finished transcription. Returns whether anything changed.
    fn pump_voice_result(&mut self) -> bool {
        let Some(VoiceSession {
            field,
            phase: VoicePhase::Transcribing(ref rx),
            ..
        }) = self.state.voice
        else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("the transcriber stopped without an answer"))
            }
        };
        self.state.voice = None;
        // The wizard moved on, or closed, while this was running.
        if self.state.wizard_step() != Some(field) {
            return true;
        }
        match result {
            Ok(text) if text.trim().is_empty() => {
                self.wizard_mut().validation = Some("Dictation: heard nothing.".to_string());
            }
            Ok(text) => insert_dictation(self.voice_field_mut(field), &text),
            Err(e) => {
                tracing::warn!(error = %e, "dictation failed");
                self.wizard_mut().validation = Some(format!("Dictation: {e:#}"));
            }
        }
        true
    }

    /// Close the wizard, discarding it. Any open dropdown goes with it, and so
    /// does the note of which agent its plugin list was filtered by, and any
    /// dictation into it.
    fn cancel_wizard(&mut self) {
        self.cancel_voice();
        self.state.wizard = None;
        self.state.plugins_filtered_for = None;
        self.state.task_ref_search = None;
        self.state.skill_search = None;
        self.state.file_search = None;
    }

    /// The whole board, archived rows excluded and no repo filter applied —
    /// what archiving reads to find an epic's children or a child's epic.
    fn unfiltered_board_tasks(&self) -> Vec<Task> {
        self.state
            .db
            .as_ref()
            .and_then(|db| db.get_board_tasks().ok())
            .unwrap_or_else(|| self.state.board.tasks.clone())
    }

    /// `x` on a Done card: archive it (an epic with its children), after a
    /// confirmation. A Done child of an open epic is refused with the reason.
    fn archive_selected_task(&mut self, task: &Task) {
        let board = self.unfiltered_board_tasks();
        match crate::db::archive_selection(&board, &task.id) {
            Ok(ids) => {
                let label = match ids.len() - 1 {
                    0 => format!("\"{}\"", task.title),
                    1 => format!("\"{}\" and its 1 child task", task.title),
                    n => format!("\"{}\" and its {n} child tasks", task.title),
                };
                self.state.archive_confirm_popup = Some(ArchiveConfirmPopup { ids, label });
            }
            Err(reason) => {
                self.state.warning_message = Some((reason, Instant::now()));
            }
        }
    }

    /// `X` in the Done column: archive every Done card shown (all lanes),
    /// skipping Done children of open epics. Elsewhere it does nothing.
    fn archive_all_done(&mut self) -> Result<()> {
        let done_column = TaskStatus::columns()
            .iter()
            .position(|s| *s == TaskStatus::Done);
        if Some(self.state.board.selected_column) != done_column {
            return Ok(());
        }
        let board = self.unfiltered_board_tasks();
        let candidates: Vec<String> = self
            .state
            .board
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .map(|t| t.id.clone())
            .collect();
        let ids = crate::db::archive_all(&board, candidates.iter().map(String::as_str));
        if ids.is_empty() {
            self.state.warning_message =
                Some(("Nothing to archive".to_string(), Instant::now()));
            return Ok(());
        }
        let label = match ids.len() {
            1 => "1 Done task".to_string(),
            n => format!("{n} Done tasks"),
        };
        self.state.archive_confirm_popup = Some(ArchiveConfirmPopup { ids, label });
        Ok(())
    }

    /// Archive rows: a DB flag only. A Done task's worktree and window are
    /// already gone, so nothing on disk is touched.
    fn perform_archive(&mut self, ids: &[String]) -> Result<()> {
        let Some(db) = self.state.db.as_mut() else {
            return Ok(());
        };
        let archived = db.archive_tasks(ids)?;
        for id in ids {
            self.state.stuck_task_notified.remove(id);
            self.state.stuck_task_idle_since.remove(id);
            self.state.phase_status_cache.remove(id);
            self.state.pane_content_hashes.remove(id);
            self.state.merge_conflict_checked.remove(id);
        }
        let message = match archived {
            1 => "Archived 1 task".to_string(),
            n => format!("Archived {n} tasks"),
        };
        self.state.warning_message = Some((message, Instant::now()));
        self.refresh_tasks()
    }

    fn delete_selected_task(&mut self) -> Result<()> {
        if let Some(task) = self.state.board.selected_task().cloned() {
            if task.status == TaskStatus::Done {
                self.archive_selected_task(&task);
                return Ok(());
            }
            // Show confirmation popup
            let child_count = self
                .state
                .board
                .tasks
                .iter()
                .filter(|t| t.parent_id.as_deref() == Some(task.id.as_str()))
                .count();
            self.state.delete_confirm_popup = Some(DeleteConfirmPopup {
                task_id: task.id.clone(),
                task_title: task.title.clone(),
                child_count,
            });
        }
        Ok(())
    }

    fn perform_delete_task(&mut self, task_id: &str) -> Result<()> {
        if let (Some(db), Some(project_path)) = (&self.state.db, &self.state.project_path) {
            if let Some(task) = db.get_task(task_id)? {
                let repo = self.repo_settings(&task);
                let cleanup_script = repo.cleanup_script;
                let repo_root = repo.root;
                // An epic's children outlive it, as plain tasks.
                if task.is_epic() {
                    db.detach_children(&task.id)?;
                }
                // Drop the task from the board first, then clean up behind it.
                // The recursive worktree delete is the whole of the freeze this
                // used to cause, and nothing below needs the card to still exist.
                db.delete_task(&task.id)?;

                self.state.stuck_task_notified.remove(&task.id);
                self.state.stuck_task_idle_since.remove(&task.id);
                self.state.phase_status_cache.remove(&task.id);
                self.state.pane_content_hashes.remove(&task.id);

                let tmux_ops = Arc::clone(&self.state.tmux_ops);
                let git_ops = Arc::clone(&self.state.git_ops);
                let project_path = project_path.clone();
                std::thread::spawn(move || {
                    delete_task_resources(
                        &task,
                        cleanup_script.as_deref(),
                        &project_path,
                        &repo_root,
                        tmux_ops.as_ref(),
                        git_ops.as_ref(),
                    );
                });

                self.refresh_tasks()?;
            }
        }
        Ok(())
    }

    fn show_task_diff(&mut self) -> Result<()> {
        if let Some(task) = self.state.board.selected_task() {
            let diff_content = if let Some(worktree_path) = &task.worktree_path {
                let mut exclude_prefixes: Vec<&str> = crate::git::AGENT_CONFIG_DIRS.to_vec();
                let plugin = self.load_task_plugin(task);
                let plugin_dirs: Vec<String> =
                    plugin.map_or_else(Vec::new, |p| p.copy_dirs.clone());
                let plugin_dir_refs: Vec<&str> = plugin_dirs.iter().map(|s| s.as_str()).collect();
                exclude_prefixes.extend(plugin_dir_refs);
                collect_task_diff(
                    worktree_path,
                    self.state.git_ops.as_ref(),
                    &exclude_prefixes,
                )
            } else {
                "(task has no worktree yet)".to_string()
            };

            self.state.diff_popup = Some(DiffPopup {
                kind: TextPopupKind::Diff,
                title: task.title.clone(),
                diff_content,
                scroll_offset: 0,
            });
        }
        Ok(())
    }

    /// The repository `b` browses: the sidebar's repo row on a workspace
    /// board, else the workspace's first repo; the project itself otherwise.
    /// A workspace root is not a git toplevel, so it is never listed.
    fn file_browser_root(&self) -> std::result::Result<(PathBuf, String), String> {
        let board_root = self.board_root();
        let Some(ws) = self.state.workspace.as_ref() else {
            let label = board_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| board_root.display().to_string());
            return Ok((board_root, label));
        };
        let rel = match self.state.repo_filter.as_deref() {
            Some(rel) => rel.to_string(),
            None => match ws.repos.first() {
                Some(repo) => repo.rel.clone(),
                None => return Err("this workspace lists no repos to browse".to_string()),
            },
        };
        Ok((
            crate::workspace::task_repo_root(&board_root, Some(&rel)),
            rel,
        ))
    }

    /// `b`: open the file browser on the current repository.
    fn open_file_browser(&mut self) {
        let (root, label) = match self.file_browser_root() {
            Ok(found) => found,
            Err(msg) => {
                self.state.warning_message = Some((msg, Instant::now()));
                return;
            }
        };
        let paths = self.state.git_ops.list_files(&root);
        if paths.is_empty() {
            self.state.warning_message =
                Some((format!("no files to browse in {label}"), Instant::now()));
            return;
        }
        self.state.file_browser = Some(FileBrowser::new(root, label, &paths, fuzzy_score));
    }

    /// Read the selected file into the viewer. A file too large, unreadable,
    /// or binary opens with a note in place of its contents.
    fn open_selected_file(&mut self) {
        let Some(browser) = self.state.file_browser.as_mut() else {
            return;
        };
        let Some(rel) = browser.selected_file() else {
            return;
        };
        let full = browser.root.join(&rel);
        let view = match std::fs::metadata(&full) {
            Err(e) => file_browser::FileView::note_only(&rel, format!("cannot read: {e}")),
            // A symlink to a FIFO or device would block the UI thread on read.
            Ok(meta) if !meta.is_file() => {
                file_browser::FileView::note_only(&rel, "not a regular file — not shown")
            }
            Ok(meta) if meta.len() > file_browser::MAX_VIEW_BYTES => {
                file_browser::FileView::note_only(
                    &rel,
                    format!(
                        "file is {} KiB — larger than {} KiB, not shown",
                        meta.len() / 1024,
                        file_browser::MAX_VIEW_BYTES / 1024
                    ),
                )
            }
            Ok(_) => match std::fs::read(&full) {
                Ok(bytes) => file_browser::view_from_bytes(&rel, &bytes),
                Err(e) => file_browser::FileView::note_only(&rel, format!("cannot read: {e}")),
            },
        };
        browser.viewer = Some(view);
    }

    fn handle_file_browser_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        use crossterm::event::KeyModifiers;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(browser) = self.state.file_browser.as_mut() else {
            return Ok(());
        };

        // The viewer: one file's contents.
        if let Some(view) = browser.viewer.as_mut() {
            let height = browser.view_height.get();
            if let Some(action) = scroll_action_for(key) {
                match action {
                    PopupScroll::Up(n) => view.scroll_by(-n, height),
                    PopupScroll::Down(n) => view.scroll_by(n, height),
                    PopupScroll::Bottom => view.bottom(height),
                }
                return Ok(());
            }
            match key.code {
                KeyCode::Char('q') => self.state.file_browser = None,
                KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => browser.viewer = None,
                KeyCode::Char('j') | KeyCode::Down => view.scroll_by(1, height),
                KeyCode::Char('k') | KeyCode::Up => view.scroll_by(-1, height),
                KeyCode::Char('g') | KeyCode::Home => view.top(),
                KeyCode::Char('G') | KeyCode::End => view.bottom(height),
                _ => {}
            }
            return Ok(());
        }

        // Typing into the filter: it owns printable keys and `Esc`.
        if browser.filter.as_ref().is_some_and(|f| f.typing) {
            match key.code {
                KeyCode::Esc => browser.cancel_filter(),
                KeyCode::Enter => {
                    if browser.selected_file().is_some() {
                        browser.stop_typing();
                        self.open_selected_file();
                    } else {
                        browser.stop_typing();
                    }
                }
                KeyCode::Backspace => browser.pop_char(),
                KeyCode::Down => browser.move_down(),
                KeyCode::Up => browser.move_up(),
                KeyCode::Char('n') if ctrl => browser.move_down(),
                KeyCode::Char('p') if ctrl => browser.move_up(),
                KeyCode::Char(c) if !ctrl && !alt => browser.push_char(c),
                _ => {}
            }
            return Ok(());
        }

        // The tree.
        if let Some(action) = scroll_action_for(key) {
            match action {
                PopupScroll::Up(n) => browser.move_by(-(n as isize)),
                PopupScroll::Down(n) => browser.move_by(n as isize),
                PopupScroll::Bottom => browser.last(),
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Char('q') => self.state.file_browser = None,
            KeyCode::Esc => {
                if browser.filter.is_some() {
                    browser.clear_filter_keep_selection();
                } else {
                    self.state.file_browser = None;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => browser.move_down(),
            KeyCode::Char('k') | KeyCode::Up => browser.move_up(),
            KeyCode::Char('g') | KeyCode::Home => browser.first(),
            KeyCode::Char('G') | KeyCode::End => browser.last(),
            KeyCode::Char('l') | KeyCode::Right => browser.expand(),
            KeyCode::Char('h') | KeyCode::Left => browser.collapse(),
            KeyCode::Char('/') => browser.start_filter(),
            KeyCode::Enter => {
                if browser.selected_is_dir() {
                    browser.toggle();
                } else {
                    self.open_selected_file();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn move_task_right(&mut self) -> Result<()> {
        let (mut task, project_path) = match (
            self.state.board.selected_task().cloned(),
            self.state.project_path.clone(),
        ) {
            (Some(t), Some(p)) => (t, p),
            _ => return Ok(()),
        };
        if self.refuse_epic_transition(&task) {
            return Ok(());
        }

        let current_status = task.status;
        let next_status = match current_status {
            TaskStatus::Backlog => Some(TaskStatus::Planning),
            TaskStatus::Planning => Some(TaskStatus::Running),
            TaskStatus::Running => Some(TaskStatus::Review),
            TaskStatus::Review => Some(TaskStatus::Done),
            TaskStatus::Done => None,
        };

        if let Some(new_status) = next_status {
            // Block moving out of Backlog when dependencies are not satisfied
            if current_status == TaskStatus::Backlog {
                if let Some(db) = &self.state.db {
                    if !db.deps_satisfied(&task) {
                        self.state.warning_message = Some((
                            "Dependencies not in Review/Done — cannot start task".to_string(),
                            Instant::now(),
                        ));
                        return Ok(());
                    }
                }
            }

            if self.check_phase_incomplete(&task, current_status, new_status) {
                return Ok(());
            }

            let handled = match (current_status, new_status) {
                (TaskStatus::Backlog, TaskStatus::Planning) => {
                    self.transition_to_planning(&mut task, &project_path)?
                }
                (TaskStatus::Planning, TaskStatus::Running) => {
                    self.transition_to_running(&mut task)?
                }
                (TaskStatus::Running, TaskStatus::Review) => {
                    self.transition_to_review(&mut task)?
                }
                (TaskStatus::Review, TaskStatus::Done) => {
                    self.transition_to_done(&mut task, &project_path)?
                }
                _ => false,
            };

            if !handled {
                task.status = new_status;
                task.updated_at = chrono::Utc::now();

                // Clear context from previous phase on transition
                task.escalation_note = None;

                if let Some(db) = &self.state.db {
                    db.update_task(&task)?;
                }

                // Clear stale phase context
                self.state.stuck_task_notified.remove(&task.id);
                self.state.stuck_task_idle_since.remove(&task.id);
                self.state.phase_status_cache.remove(&task.id);
            }
        }
        self.refresh_tasks()?;
        Ok(())
    }

    /// Refuses a phase transition for an epic, with a warning. Returns true when
    /// `task` is an epic and the caller must stop.
    fn refuse_epic_transition(&mut self, task: &Task) -> bool {
        if !task.is_epic() {
            return false;
        }
        self.state.warning_message = Some((
            "Epics research and split — they never enter Planning (R research, s split)"
                .to_string(),
            Instant::now(),
        ));
        true
    }

    /// Check if the current phase is incomplete (artifact missing + agent still running).
    /// Returns true if a confirmation popup was shown and the caller should return early.
    fn check_phase_incomplete(
        &mut self,
        task: &Task,
        current_status: TaskStatus,
        new_status: TaskStatus,
    ) -> bool {
        if self.state.skip_move_confirm {
            return false;
        }
        if !matches!(
            current_status,
            TaskStatus::Planning | TaskStatus::Running | TaskStatus::Review
        ) {
            return false;
        }
        let plugin = self.load_task_plugin(task);
        let Some(ref wt_path) = task.worktree_path else {
            return false;
        };
        if phase_artifact_fresh(
            wt_path,
            current_status,
            &plugin,
            task.cycle,
            task.phase_entered_at,
        ) {
            return false;
        }
        let agent_running = task.session_name.as_ref().is_some_and(|target| {
            self.state.tmux_ops.window_exists(target).unwrap_or(false)
                && is_agent_active(&*self.state.tmux_ops, target, Some(task.agent.as_str()))
        });
        if agent_running {
            self.state.move_confirm_popup = Some(MoveConfirmPopup {
                task_id: task.id.clone(),
                from_status: current_status,
                to_status: new_status,
            });
            return true;
        }
        false
    }

    /// Backlog → Planning: create worktree and tmux window, or reuse existing research session.
    /// Returns Ok(true) if handled separately (setup spawned, warning shown), Ok(false) to continue with db update.
    fn transition_to_planning(&mut self, task: &mut Task, project_path: &Path) -> Result<bool> {
        if self.refuse_epic_transition(task) {
            return Ok(true);
        }
        if task.plugin.is_none() {
            task.plugin = self.state.config.workflow_plugin.clone();
        }
        let plugin = self.load_task_plugin(task);

        // Block if planning phase doesn't accept {task} and no prior phase artifact exists
        if plugin
            .as_ref()
            .is_some_and(|p| !p.phase_accepts_task("planning"))
        {
            let has_research = task
                .worktree_path
                .as_ref()
                .is_some_and(|wt| research_artifact_exists(wt, &task.id, &plugin));
            if !has_research {
                self.state.warning_message = Some((
                    "Research phase required first — press R to start research".to_string(),
                    std::time::Instant::now(),
                ));
                return Ok(true);
            }
        }

        let (planning_agent, agent_switch) =
            needs_agent_switch(&self.state.config, task, "planning");

        let has_live_session = task_has_live_session(task, self.state.tmux_ops.as_ref());
        if has_live_session {
            // Reuse existing session from research
            let target = task.session_name.clone().unwrap();
            let task_content = task.content_text();
            let planning_phase = determine_phase_variant(
                "planning",
                task.worktree_path.as_deref(),
                &task.id,
                &plugin,
                task.cycle,
            );
            let skill_cmd = resolve_skill_command(
                &plugin,
                planning_phase,
                &planning_agent,
                &task_content,
                task.cycle,
                &task.id,
                true,
            );
            // Non-collapsed twin for the argv path (see `spawn_send_to_agent`).
            let skill_cmd_launch = resolve_skill_command(
                &plugin,
                planning_phase,
                &planning_agent,
                &task_content,
                task.cycle,
                &task.id,
                false,
            );
            let prompt =
                resolve_prompt(&plugin, planning_phase, &task_content, &task.id, task.cycle);
            let prompt_trigger = resolve_prompt_trigger(&plugin, planning_phase);
            let auto_dismiss = plugin
                .as_ref()
                .map_or_else(Vec::new, |p| p.auto_dismiss.clone());
            spawn_send_to_agent(
                Arc::clone(&self.state.tmux_ops),
                Arc::clone(&self.state.agent_registry),
                task.id.clone(),
                self.state.config.agent_hooks,
                self.state.config.auto_trust,
                target,
                task.agent.clone(),
                planning_agent.clone(),
                agent_switch,
                skill_cmd,
                skill_cmd_launch,
                prompt,
                prompt_trigger,
                task_content,
                auto_dismiss,
                task.worktree_path.clone(),
                project_path.to_path_buf(),
                plugin,
                self.task_profile_env(task),
            );
            task.agent = planning_agent;
            return Ok(false);
        }

        if self.state.setup_rx.is_some() {
            return Ok(true);
        }

        // Create worktree + tmux window from scratch (non-blocking)
        let task_content = task.content_text();
        let prompt = resolve_prompt(&plugin, "planning", &task_content, &task.id, task.cycle);
        let skill_cmd = resolve_skill_command(
            &plugin,
            "planning",
            &planning_agent,
            &task_content,
            task.cycle,
            &task.id,
            true,
        );
        // The launch lane hands the command to the process in argv, so it keeps the
        // task's own line structure. Only the send-after-ready fallback below needs
        // the flattened form. See `resolve_skill_command`.
        let skill_cmd_launch = resolve_skill_command(
            &plugin,
            "planning",
            &planning_agent,
            &task_content,
            task.cycle,
            &task.id,
            false,
        );
        let prompt_trigger = resolve_prompt_trigger(&plugin, "planning");
        let project_name = self.state.project_name.clone();
        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let git_ops = Arc::clone(&self.state.git_ops);
        let agent_ops = self.state.agent_registry.get(&planning_agent);
        let task_id = task.id.clone();
        let task_title = task.title.clone();
        let plugin_name = task.plugin.clone();
        let planning_agent_clone = planning_agent.clone();
        let auto_dismiss = plugin
            .as_ref()
            .map_or_else(Vec::new, |p| p.auto_dismiss.clone());
        let project_path = project_path.to_path_buf();

        // Pre-fetch referenced task info (DB isn't Send, so fetch before spawning thread)
        let setup = self.setup_params(
            task,
            &planning_agent,
            &plugin,
            &project_path,
            prompt.clone(),
            skill_cmd_launch,
        );

        let (tx, rx) = mpsc::channel();
        self.state.setup_rx = Some(rx);

        let auto_trust = self.state.config.auto_trust;
        std::thread::spawn(move || {
            let mut tmp_task = Task::new(&task_title, &planning_agent_clone, &project_name);
            tmp_task.id = task_id.clone();
            tmp_task.plugin = plugin_name.clone();

            let result = setup_task_worktree(
                &mut tmp_task,
                &setup,
                tmux_ops.as_ref(),
                git_ops.as_ref(),
                agent_ops.as_ref(),
            );

            match result {
                Ok(WorktreeSetup {
                    target,
                    launched_with_prompt,
                    warning,
                }) => {
                    let _ = tx.send(SetupResult {
                        task_id: task_id.clone(),
                        session_name: tmp_task.session_name.unwrap_or_default(),
                        worktree_path: tmp_task.worktree_path.unwrap_or_default(),
                        branch_name: tmp_task.branch_name.unwrap_or_default(),
                        new_status: Some(TaskStatus::Planning),
                        agent: planning_agent_clone.clone(),
                        plugin: plugin_name,
                        warning,
                        profile: setup.profile.clone(),
                        error: None,
                    });
                    // Skip the whole send-after-ready dance when the agent was
                    // launched with the opening message already in argv.
                    if launched_with_prompt {
                        // nothing to send
                    } else if let Some(target) = wait_for_agent_ready(
                        &tmux_ops,
                        &target,
                        Some(&planning_agent_clone),
                        auto_trust,
                    ) {
                        send_skill_and_prompt(
                            &tmux_ops,
                            &target,
                            &skill_cmd,
                            &prompt,
                            &prompt_trigger,
                            &task_content,
                            &planning_agent_clone,
                            &auto_dismiss,
                            false,
                        );
                    }
                }
                Err(e) => {
                    let _ = tx.send(SetupResult {
                        task_id,
                        session_name: String::new(),
                        worktree_path: String::new(),
                        branch_name: String::new(),
                        new_status: None,
                        agent: planning_agent_clone,
                        plugin: plugin_name,
                        warning: None,
                        profile: None,
                        error: Some(format!("Planning setup failed: {}", e)),
                    });
                }
            }
        });

        Ok(true)
    }

    /// Planning → Running: send execution skill/prompt to agent.
    /// Always returns Ok(false) to continue with db update.
    fn transition_to_running(&mut self, task: &mut Task) -> Result<bool> {
        if let Some(session_name) = &task.session_name {
            let plugin = self.load_task_plugin(task);
            let (running_agent, agent_switch) =
                needs_agent_switch(&self.state.config, task, "running");
            let task_content = task.content_text();
            let run_phase = determine_phase_variant(
                "running",
                task.worktree_path.as_deref(),
                &task.id,
                &plugin,
                task.cycle,
            );
            let skill_cmd = resolve_skill_command(
                &plugin,
                run_phase,
                &running_agent,
                &task_content,
                task.cycle,
                &task.id,
                true,
            );
            // Non-collapsed twin for the argv path (see `spawn_send_to_agent`).
            let skill_cmd_launch = resolve_skill_command(
                &plugin,
                run_phase,
                &running_agent,
                &task_content,
                task.cycle,
                &task.id,
                false,
            );
            let prompt = resolve_prompt(&plugin, run_phase, &task_content, &task.id, task.cycle);
            let prompt_trigger = resolve_prompt_trigger(&plugin, run_phase);
            let auto_dismiss = plugin
                .as_ref()
                .map_or_else(Vec::new, |p| p.auto_dismiss.clone());
            spawn_send_to_agent(
                Arc::clone(&self.state.tmux_ops),
                Arc::clone(&self.state.agent_registry),
                task.id.clone(),
                self.state.config.agent_hooks,
                self.state.config.auto_trust,
                session_name.clone(),
                task.agent.clone(),
                running_agent.clone(),
                agent_switch,
                skill_cmd,
                skill_cmd_launch,
                prompt,
                prompt_trigger,
                task_content,
                auto_dismiss,
                task.worktree_path.clone(),
                self.state.project_path.clone().unwrap_or_default(),
                plugin,
                self.task_profile_env(task),
            );
            task.agent = running_agent;
        }
        Ok(false)
    }

    /// Running → Review: asks about a PR, or pushes to the existing one. The
    /// task enters Review — and is sent the review — only once that dialog is
    /// answered or the push succeeds (`enter_review`), so Esc cancels the move.
    /// Returns Ok(true) always (PR push or review confirm popup shown).
    fn transition_to_review(&mut self, task: &mut Task) -> Result<bool> {
        // PR already exists (task was resumed from Review) — push new changes
        if task.pr_number.is_some() {
            self.state.pr_status_popup = Some(PrStatusPopup {
                status: PrCreationStatus::Pushing,
                pr_url: None,
                error_message: None,
            });

            let task_clone = task.clone();
            let git_ops = Arc::clone(&self.state.git_ops);
            // The commit carries the work done so far, by the running agent.
            let agent_ops = self.state.agent_registry.get(&task.agent);

            let (tx, rx) = mpsc::channel();
            self.state.pr_creation_rx = Some(rx);

            std::thread::spawn(move || {
                let outcome =
                    push_changes_to_existing_pr(&task_clone, git_ops.as_ref(), agent_ops.as_ref())
                        .map(|pr_url| PrOutcome {
                            pr_number: None,
                            pr_url,
                        })
                        .map_err(|e| e.to_string());
                let _ = tx.send(PrResult {
                    task_id: task_clone.id,
                    outcome,
                });
            });

            return Ok(true);
        }

        // No PR yet — show confirmation popup. A branch with nothing to carry
        // is told so here, before an agent writes a description for nothing.
        let nothing_to_pr = match (&task.worktree_path, &task.branch_name) {
            (Some(wt), Some(_)) => nothing_to_pr(
                &*self.state.git_ops,
                Path::new(wt),
                self.configured_base(task).as_deref(),
            ),
            _ => None,
        };
        self.state.review_confirm_popup = Some(ReviewConfirmPopup {
            task_id: task.id.clone(),
            task_title: task.title.clone(),
            nothing_to_pr,
        });
        Ok(true)
    }

    /// Review → Done: check PR state, uncommitted changes, or clean up.
    /// Returns Ok(true) if a confirmation popup was shown, Ok(false) to continue with db update.
    fn transition_to_done(&mut self, task: &mut Task, project_path: &Path) -> Result<bool> {
        if let Some(pr_number) = task.pr_number {
            let pr_state = self
                .state
                .git_provider_ops
                .get_pr_state(&self.task_repo_root(task), pr_number)?;
            let confirm_state = match pr_state {
                PullRequestState::Merged => DoneConfirmPrState::Merged,
                PullRequestState::Closed => DoneConfirmPrState::Closed,
                PullRequestState::Open => DoneConfirmPrState::Open,
                PullRequestState::Unknown => DoneConfirmPrState::Unknown,
            };
            self.state.done_confirm_popup = Some(DoneConfirmPopup {
                task_id: task.id.clone(),
                pr_number,
                pr_state: confirm_state,
            });
            return Ok(true);
        }

        // No PR — check for uncommitted changes
        let has_uncommitted = task
            .worktree_path
            .as_ref()
            .is_some_and(|wt| self.state.git_ops.has_changes(Path::new(wt)));
        if has_uncommitted {
            self.state.done_confirm_popup = Some(DoneConfirmPopup {
                task_id: task.id.clone(),
                pr_number: 0,
                pr_state: DoneConfirmPrState::UncommittedChanges,
            });
            return Ok(true);
        }

        // Clean — spawn background cleanup
        let session_name = task.session_name.clone();
        let worktree_path = task.worktree_path.clone();
        let branch_name = task.branch_name.clone();
        let agent = task.agent.clone();
        task.session_name = None;
        task.worktree_path = None;

        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let git_ops = Arc::clone(&self.state.git_ops);
        let task_id_clone = task.id.clone();
        let project_path_clone = project_path.to_path_buf();
        let repo = self.repo_settings(task);
        let cleanup_script = repo.cleanup_script;
        let repo_root = repo.root;
        std::thread::spawn(move || {
            cleanup_task_resources(
                &task_id_clone,
                &agent,
                &branch_name,
                &session_name,
                &worktree_path,
                cleanup_script.as_deref(),
                &project_path_clone,
                &repo_root,
                tmux_ops.as_ref(),
                git_ops.as_ref(),
            );
        });
        Ok(false)
    }

    /// Start a research session for a Backlog task (creates worktree, reused in planning).
    ///
    /// `restart`: the task already has a session (a broken or stale research
    /// run). Its window is reaped and killed, the phase is re-stamped so the old
    /// `research.md` does not read as Ready, and setup skips the init work
    /// (`SetupParams::restart`) but redeploys skills, hooks and MCP configs.
    fn start_research(&mut self, task_id: &str, restart: bool) -> Result<()> {
        // Don't start if a setup is already in progress
        if self.state.setup_rx.is_some() {
            return Ok(());
        }

        let mut task = {
            let Some(db) = &self.state.db else {
                return Ok(());
            };
            let Some(task) = db.get_task(task_id)? else {
                return Ok(());
            };
            // Block research when dependencies are not satisfied
            if task.status == TaskStatus::Backlog && !db.deps_satisfied(&task) {
                self.state.warning_message = Some((
                    "Dependencies not in Review/Done — cannot start task".to_string(),
                    Instant::now(),
                ));
                return Ok(());
            }
            task
        };
        let Some(project_path) = self.state.project_path.clone() else {
            return Ok(());
        };

        // Stamp plugin on task for research (only if not already set at task creation).
        // An epic always runs the built-in flow, whatever it was created with.
        if task.is_epic() {
            task.plugin = Some(crate::core::actions::EPIC_PLUGIN.to_string());
        } else if task.plugin.is_none() {
            task.plugin = self.state.config.workflow_plugin.clone();
        }
        let plugin_name = task.plugin.clone();
        let plugin = self.load_task_plugin(&task);

        // Block if plugin has no research command (e.g. OpenSpec uses planning as first phase)
        let has_research_cmd = plugin
            .as_ref()
            .is_some_and(|p| p.commands.research.is_some() || p.commands.preresearch.is_some());
        if !has_research_cmd {
            self.state.warning_message = Some((
                "This plugin has no research phase — move to Planning instead".to_string(),
                std::time::Instant::now(),
            ));
            return Ok(());
        }

        let agent_name = phase_agent(&self.state.config, &task, "research").to_string();

        let task_content = task.content_text();

        let project_name = self.state.project_name.clone();

        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let git_ops = Arc::clone(&self.state.git_ops);
        let agent_ops = self.state.agent_registry.get(&agent_name);

        let task_id = task.id.clone();
        let task_title = task.title.clone();
        let task_cycle = task.cycle;
        let auto_dismiss = plugin
            .as_ref()
            .map_or_else(Vec::new, |p| p.auto_dismiss.clone());

        let (tx, rx) = mpsc::channel();
        self.state.setup_rx = Some(rx);

        let auto_trust = self.state.config.auto_trust;
        // Research keeps the send-after-ready path for now: its skill is resolved
        // later in the thread, and the launch lane is planning-only. The prompt is
        // empty for the same reason — it is resolved after worktree creation.
        let mut setup =
            self.setup_params(&task, &agent_name, &plugin, &project_path, String::new(), None);
        let old_target = if restart {
            setup.restart = true;
            self.state.stuck_task_notified.remove(&task_id);
            self.state.stuck_task_idle_since.remove(&task_id);
            self.state.phase_status_cache.remove(&task_id);
            self.state.pane_content_hashes.remove(&task_id);
            if let Some(db) = &self.state.db {
                db.stamp_phase_entered(&task_id, chrono::Utc::now())?;
            }
            task.session_name.clone()
        } else {
            None
        };
        std::thread::spawn(move || {
            // Sequential, before setup creates a window that likely has the same name.
            if let Some(old) = old_target {
                replace_task_window(&task_id, &old, tmux_ops.as_ref());
            }
            // Create a temporary task to pass to setup_task_worktree
            let mut tmp_task = Task::new(&task_title, &agent_name, &project_name);
            tmp_task.id = task_id.clone();
            tmp_task.plugin = plugin_name.clone();

            // setup_task_worktree creates the worktree and copies files (including preresearch artifacts if they exist at root)
            // We pass an empty prompt here — the actual prompt is resolved after worktree creation
            let result = setup_task_worktree(
                &mut tmp_task,
                &setup,
                tmux_ops.as_ref(),
                git_ops.as_ref(),
                agent_ops.as_ref(),
            );

            match result {
                Ok(WorktreeSetup {
                    target,
                    launched_with_prompt,
                    warning,
                }) => {
                    let worktree_path = tmp_task.worktree_path.clone().unwrap_or_default();

                    // Determine preresearch vs research by checking if preresearch artifacts
                    // exist in the worktree (they would have been copied from project root via copy_files)
                    let use_preresearch = plugin.as_ref().is_some_and(|p| {
                        p.commands.preresearch.is_some()
                            && !p.artifacts.preresearch.is_empty()
                            && !p
                                .artifacts
                                .preresearch
                                .iter()
                                .all(|a| Path::new(&worktree_path).join(a).exists())
                    });
                    let research_phase = if use_preresearch {
                        "preresearch"
                    } else {
                        "research"
                    };

                    let prompt = resolve_prompt(
                        &plugin,
                        research_phase,
                        &task_content,
                        &task_id,
                        task_cycle,
                    );
                    let skill_cmd = resolve_skill_command(
                        &plugin,
                        research_phase,
                        &agent_name,
                        &task_content,
                        task_cycle,
                        &task_id,
                        true,
                    );
                    let prompt_trigger = resolve_prompt_trigger(&plugin, research_phase);

                    let _ = tx.send(SetupResult {
                        task_id: task_id.clone(),
                        session_name: tmp_task.session_name.unwrap_or_default(),
                        worktree_path,
                        branch_name: tmp_task.branch_name.unwrap_or_default(),
                        new_status: None, // stays in Backlog
                        agent: agent_name.clone(),
                        plugin: plugin_name,
                        warning,
                        profile: setup.profile.clone(),
                        error: None,
                    });

                    // Wait for agent ready and send skill+prompt
                    // Skip the whole send-after-ready dance when the agent was
                    // launched with the opening message already in argv.
                    if launched_with_prompt {
                        // nothing to send
                    } else if let Some(target) =
                        wait_for_agent_ready(&tmux_ops, &target, Some(&agent_name), auto_trust)
                    {
                        send_skill_and_prompt(
                            &tmux_ops,
                            &target,
                            &skill_cmd,
                            &prompt,
                            &prompt_trigger,
                            &task_content,
                            &agent_name,
                            &auto_dismiss,
                            false,
                        );
                    }
                }
                Err(e) => {
                    let _ = tx.send(SetupResult {
                        task_id,
                        session_name: String::new(),
                        worktree_path: String::new(),
                        branch_name: String::new(),
                        new_status: None,
                        agent: agent_name,
                        plugin: plugin_name,
                        warning: None,
                        profile: None,
                        error: Some(format!("Research setup failed: {}", e)),
                    });
                }
            }
        });

        Ok(())
    }

    /// Splits a researched epic into child tasks: opens a fresh agent session
    /// in the epic's worktree running `/agtx:split`, which proposes the missing
    /// children, waits for the user to confirm, and creates them under the epic.
    ///
    /// Always a fresh session — a previous research or split conversation is
    /// discarded — so the split reads the research and the current children,
    /// not whatever the last session was in the middle of.
    fn start_epic_split(&mut self, epic_id: &str) -> Result<()> {
        let refuse = |state: &mut AppState, msg: &str| {
            state.warning_message = Some((msg.to_string(), Instant::now()));
        };
        let (Some(db), Some(project_path)) =
            (self.state.db.as_ref(), self.state.project_path.clone())
        else {
            return Ok(());
        };
        let Some(mut epic) = db.get_task(epic_id)? else {
            return Ok(());
        };
        if !epic.is_epic() {
            refuse(&mut self.state, "Only an epic can be split");
            return Ok(());
        }
        if epic.status == TaskStatus::Done {
            refuse(&mut self.state, "This epic is closed — all its children are Done");
            return Ok(());
        }
        if self.state.setup_rx.is_some() {
            refuse(&mut self.state, "A task setup is in progress — try again shortly");
            return Ok(());
        }
        let Some(worktree) = epic
            .worktree_path
            .clone()
            .filter(|wt| Path::new(wt).join(".agtx").join("research.md").is_file())
        else {
            refuse(&mut self.state, "Research the epic first — press R");
            return Ok(());
        };
        let children = db.get_children(&epic.id)?;

        let agent_name = phase_agent(&self.state.config, &epic, "research").to_string();
        let all_agents = collect_phase_agents(&self.state.config, &epic);
        let plugin = self.load_task_plugin(&epic);
        let window_name = format!("task-{}", generate_task_slug(&epic.id, &epic.title));
        let tmux_project_name = self.state.tmux_project_name.clone();
        let target = format!("{}:{}", tmux_project_name, window_name);
        let old_target = epic.session_name.clone();

        let skill_cmd =
            skills::transform_plugin_command(&format!("/agtx:split {}", epic.id), &agent_name);
        let repos = self
            .state
            .workspace
            .as_ref()
            .map(|ws| ws.repos.clone())
            .unwrap_or_default();
        let prompt = split_prompt(&epic, &children, &repos);
        let launch_text = compose_launch_text(skill_cmd.as_deref(), &prompt);
        let agent_ops = self.state.agent_registry.get(&agent_name);
        let launched_with_prompt =
            agent::spec::can_launch_with_prompt(agent_ops.prompt_injection(), &launch_text);
        let agent_cmd = if launched_with_prompt {
            agent_ops.build_interactive_command(&launch_text)
        } else {
            agent_ops.build_interactive_command("")
        };

        epic.session_name = Some(target.clone());
        epic.agent = agent_name.clone();
        epic.plugin = Some(crate::core::actions::EPIC_PLUGIN.to_string());
        epic.updated_at = chrono::Utc::now();
        db.update_task(&epic)?;
        self.state.stuck_task_notified.remove(&epic.id);
        self.state.stuck_task_idle_since.remove(&epic.id);
        self.state.phase_status_cache.remove(&epic.id);
        self.state.pane_content_hashes.remove(&epic.id);

        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let agent_hooks = self.state.config.agent_hooks;
        let auto_trust = self.state.config.auto_trust;
        let task_id = epic.id.clone();
        let profile_env = self.task_profile_env(&epic);
        std::thread::spawn(move || {
            if let Some(old) = old_target {
                replace_task_window(&task_id, &old, tmux_ops.as_ref());
            }
            // Redeploy, so a worktree researched by an older binary has the split skill.
            let agent_refs: Vec<&str> = all_agents.iter().map(|s| s.as_str()).collect();
            write_skills_to_worktree(&worktree, &project_path, &plugin, &agent_refs, agent_hooks);
            ensure_project_tmux_session(&tmux_project_name, &project_path, tmux_ops.as_ref());
            if let Err(e) = tmux_ops.create_window(
                &tmux_project_name,
                &window_name,
                &worktree,
                Some(agent_cmd),
                true,
                &agtx_task_env(&task_id, &worktree, &profile_env),
            ) {
                tracing::warn!(task_id = %task_id, error = %e, "Failed to open the epic split session");
                return;
            }
            if !launched_with_prompt {
                if let Some(target) =
                    wait_for_agent_ready(&tmux_ops, &target, Some(&agent_name), auto_trust)
                {
                    send_skill_and_prompt(
                        &tmux_ops,
                        &target,
                        &skill_cmd,
                        &prompt,
                        &None,
                        &prompt,
                        &agent_name,
                        &[],
                        false,
                    );
                }
            }
        });

        self.state.warning_message = Some((
            "Splitting the epic in a fresh session — confirm the proposal there".to_string(),
            Instant::now(),
        ));
        self.refresh_tasks()?;
        Ok(())
    }

    /// Build and open the dependency-graph overlay for the current project's tasks.
    fn show_dependency_graph(&mut self) -> Result<()> {
        let Some(db) = self.state.db.as_ref() else {
            return Ok(());
        };
        let tasks = db.get_board_tasks().unwrap_or_default();
        if tasks.is_empty() {
            self.state.warning_message = Some((
                "No tasks to show in the dependency view".to_string(),
                Instant::now(),
            ));
            return Ok(());
        }
        let graph = crate::tui::dep_graph::build_dep_graph(&tasks, |t| db.deps_satisfied(t));
        // Start the cursor on the first unblocked node if there is one.
        let selected = graph.nodes.iter().position(|n| n.unblocked).unwrap_or(0);
        self.state.dep_graph_popup = Some(DepGraphPopup {
            graph,
            selected,
            marked: HashSet::new(),
            scroll_levels: Cell::new(0),
            visible_levels: Cell::new(1),
        });
        Ok(())
    }

    /// Key handling for the dependency-graph overlay.
    /// Keys for the `W` overlay.
    ///
    /// Closing it does **not** stop the server: someone opens this, scans, and
    /// closes it while carrying on with the board. Only `s` and quitting stop
    /// serving.
    fn handle_mobile_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(popup) = self.state.mobile_popup.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('W') => {
                self.state.mobile_popup = None;
            }
            // Each key is a whole action, not a mode plus a trigger.
            KeyCode::Char('s') => popup.serve(
                &mut self.state.serve_session,
                crate::tui::serve_control::DEFAULT_PORT,
                crate::tui::serve_control::Reach::Lan,
            ),
            KeyCode::Char('t') => popup.serve(
                &mut self.state.serve_session,
                crate::tui::serve_control::DEFAULT_PORT,
                crate::tui::serve_control::Reach::Tailnet,
            ),
            KeyCode::Char('x') => popup.revoke_selected(),
            KeyCode::Char('j') | KeyCode::Down => popup.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => popup.move_selection(-1),
            KeyCode::Char('r') => {
                popup.reload_devices();
                popup.message = Some("Reloaded.".to_string());
            }
            // Swallow everything else rather than letting it reach the board
            // behind the overlay.
            _ => {}
        }
        Ok(())
    }

    /// The repositories `F` syncs: every repo of a workspace board (only the
    /// one the sidebar narrowed to, when it did), else the project itself.
    /// Each with the base branch its worktrees are cut from.
    fn sync_targets(&self) -> Vec<crate::tui::sync::SyncTarget> {
        let Some(board_root) = self.state.project_path.clone() else {
            return Vec::new();
        };
        let base_for = |rel: Option<&str>| {
            let settings = crate::workspace::RepoSettings::load(
                &board_root,
                rel,
                &self.state.config,
                self.state.flags.no_init_scripts,
            );
            if settings.base_branch.is_empty() {
                git::detect_main_branch(&settings.root).unwrap_or_else(|_| "main".to_string())
            } else {
                settings.base_branch
            }
        };
        match self.state.workspace.as_ref() {
            Some(ws) => ws
                .repos
                .iter()
                .filter(|r| self.state.repo_filter.as_ref().is_none_or(|f| *f == r.rel))
                .map(|r| crate::tui::sync::SyncTarget {
                    name: r.rel.clone(),
                    root: r.root.clone(),
                    base: base_for(Some(&r.rel)),
                })
                .collect(),
            None => {
                let name = board_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| board_root.display().to_string());
                vec![crate::tui::sync::SyncTarget {
                    name,
                    base: base_for(None),
                    root: board_root,
                }]
            }
        }
    }

    /// `F`: show the hidden sync (running, or finished and not yet looked at),
    /// or start one. Never two at once — a second `git fetch` on the same repo
    /// would only contend for its lock. A popup closed after finishing is
    /// dropped, so a kept one is always one the user has not seen out.
    fn start_repo_sync(&mut self) {
        if let Some(popup) = self.state.sync_popup.as_mut() {
            popup.visible = true;
            return;
        }
        let targets = self.sync_targets();
        if targets.is_empty() {
            self.state.warning_message =
                Some(("No repositories to sync".to_string(), Instant::now()));
            return;
        }
        self.state.sync_popup = Some(crate::tui::sync::SyncPopup::start(targets));
    }

    /// Keys for the `F` overlay. Closing a running sync hides it; the run
    /// carries on and reports when done.
    fn handle_sync_popup_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        if let Some(popup) = self.state.sync_popup.as_mut() {
            // Clamp to what the last frame could show, as the `?` overlay does.
            let last = popup.max_scroll.get();
            let clamp = |row: i64| -> usize { row.clamp(0, last as i64) as usize };
            let at = popup.scroll.min(last) as i64;
            let to = if let Some(action) = scroll_action_for(key) {
                Some(match action {
                    PopupScroll::Up(n) => clamp(at - n as i64),
                    PopupScroll::Down(n) => clamp(at + n as i64),
                    PopupScroll::Bottom => last,
                })
            } else {
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => Some(clamp(at + 1)),
                    KeyCode::Char('k') | KeyCode::Up => Some(clamp(at - 1)),
                    KeyCode::Char('g') | KeyCode::Home => Some(0),
                    KeyCode::Char('G') | KeyCode::End => Some(last),
                    _ => None,
                }
            };
            if let Some(to) = to {
                popup.scroll = to;
                return Ok(());
            }
        }
        if let KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('F') | KeyCode::Enter = key.code
        {
            match self.state.sync_popup.as_mut() {
                Some(popup) if !popup.finished() => popup.visible = false,
                _ => self.state.sync_popup = None,
            }
        }
        // Everything else is swallowed rather than reaching the board.
        Ok(())
    }

    /// The `F` overlay: a progress line, then one row per repository — name,
    /// base, what happened — scrolled when there are more than fit, then the
    /// keys. The progress line and the keys are always on screen.
    fn draw_sync_popup(
        popup: &crate::tui::sync::SyncPopup,
        frame: &mut Frame,
        area: Rect,
        theme: &crate::config::ThemeConfig,
    ) {
        use crate::tui::sync::{row_label, row_window, LabelTone};
        use ratatui::widgets::Clear;

        let text = hex_to_color(&theme.color_text);
        let dim = hex_to_color(&theme.color_dimmed);
        let selected = hex_to_color(&theme.color_selected);
        let accent = hex_to_color(&theme.color_accent);

        let name_width = popup
            .rows
            .iter()
            .map(|r| r.name.chars().count() + r.base.chars().count() + 3)
            .max()
            .unwrap_or(0);
        let rows: Vec<(String, String, LabelTone)> = popup
            .rows
            .iter()
            .map(|row| {
                let (label, tone) = row_label(&row.state);
                (format!("{} ({})", row.name, row.base), label, tone)
            })
            .collect();
        let progress = popup.progress();

        // Sized for every row, not only the visible ones, so the box does not
        // change width while scrolling.
        let widest = rows
            .iter()
            .map(|(_, label, _)| name_width + 2 + label.chars().count())
            .chain([progress.chars().count(), 40])
            .max()
            .unwrap_or(0) as u16;
        let width = (widest + 4).clamp(40, area.width.saturating_sub(4).max(1));
        // Progress line, rows, a spacer and the keys, inside the border.
        const CHROME: u16 = 3;
        let height =
            (rows.len() as u16 + CHROME + 2).min(area.height.saturating_sub(2).max(1));
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        let inner_width = popup_area.width.saturating_sub(4) as usize;
        let visible = popup_area.height.saturating_sub(2 + CHROME) as usize;
        let (first, end, max_scroll) = row_window(rows.len(), visible, popup.scroll);
        popup.max_scroll.set(max_scroll);

        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            truncate_str(&progress, inner_width),
            Style::default().fg(text),
        ))];
        // One row is one line: a long reason is cut, never wrapped, or the
        // window above would hold fewer rows than it counted.
        for (head, label, tone) in &rows[first..end] {
            let colour = match tone {
                LabelTone::Pending => dim,
                LabelTone::Updated => selected,
                LabelTone::Quiet => dim,
                LabelTone::Attention => accent,
                LabelTone::Error => Color::Red,
            };
            let head = truncate_str(head, inner_width);
            let used = head.chars().count();
            let pad = name_width.saturating_sub(used) + 2;
            let room = inner_width.saturating_sub(used + pad);
            lines.push(Line::from(vec![
                Span::styled(head, Style::default().fg(text)),
                Span::raw(" ".repeat(pad.min(inner_width.saturating_sub(used)))),
                Span::styled(truncate_str(label, room), Style::default().fg(colour)),
            ]));
        }
        let mut more = Vec::new();
        if first > 0 {
            more.push(format!("\u{2191} {first} more"));
        }
        if end < rows.len() {
            more.push(format!("\u{2193} {} more", rows.len() - end));
        }
        lines.push(Line::from(Span::styled(
            more.join("  "),
            Style::default().fg(dim),
        )));
        let close = if popup.finished() {
            "Esc close"
        } else {
            "Esc hide (keeps running)"
        };
        let keys = if max_scroll > 0 {
            format!("j/k scroll \u{b7} {close}")
        } else {
            close.to_string()
        };
        lines.push(Line::from(Span::styled(
            truncate_str(&keys, inner_width),
            Style::default().fg(dim),
        )));

        frame.render_widget(Clear, popup_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(hex_to_color(&theme.color_popup_border)))
            .padding(Padding::horizontal(1))
            .title(Span::styled(
                " Sync repos ",
                Style::default().fg(hex_to_color(&theme.color_popup_header)),
            ));
        frame.render_widget(Paragraph::new(lines).block(block), popup_area);
    }

    /// The `W` overlay: a QR to scan, and the devices already paired.
    fn draw_mobile_popup(
        popup: &crate::tui::serve_control::MobilePopup,
        session: Option<&crate::tui::serve_control::ServeSession>,
        frame: &mut Frame,
        area: Rect,
        theme: &crate::config::ThemeConfig,
    ) {
        use ratatui::widgets::Clear;

        let accent = hex_to_color(&theme.color_accent);
        let dim = hex_to_color(&theme.color_dimmed);
        let text = hex_to_color(&theme.color_text);
        let selected = hex_to_color(&theme.color_selected);

        let qr = session.and_then(|s| crate::tui::serve_control::qr_grid(&s.url));
        // The QR is the widest thing here and it must not wrap — a wrapped QR
        // is unscannable and reads as corruption rather than as a layout bug.
        // Two module rows per text row, so the height is half the width.
        let qr_width = qr.as_ref().map_or(0, |(w, _)| *w);
        let qr_height = qr_width.div_ceil(2);

        let serving = session.is_some();

        let mut lines: Vec<Line> = Vec::new();

        match (session, &qr) {
            (Some(session), Some((total, dark))) => {
                lines.extend(qr_lines(*total, dark));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    session.url.clone(),
                    Style::default().fg(accent),
                )));
                lines.push(Line::from(Span::styled(
                    "Scan it. The code is single-use; paired devices need nothing.",
                    Style::default().fg(dim),
                )));
                // Say the reach out loud. A QR invites the assumption that it
                // works from anywhere, and a private address does not — the
                // failure is a phone on mobile data timing out against an
                // unroutable host, which looks like a broken pairing rather
                // than a network that was never going to carry it.
                lines.push(Line::from(Span::styled(
                    if session.is_lan_only() {
                        "Works on this wifi only — a private address is unroutable from mobile data."
                    } else {
                        "Reachable from outside this network."
                    },
                    Style::default().fg(selected),
                )));
            }
            (Some(session), None) => {
                lines.push(Line::from(Span::styled(
                    session.url.clone(),
                    Style::default().fg(accent),
                )));
            }
            (None, _) => {
                // Both options, each stating what it gives. The alternative —
                // one key setting a mode another key acts on — means neither
                // label can say what pressing it will do.
                lines.push(Line::from(Span::styled(
                    "Not serving.",
                    Style::default().fg(dim),
                )));
                lines.push(Line::from(""));
                for (key, reach) in [
                    ("s", crate::tui::serve_control::Reach::Lan),
                    ("t", crate::tui::serve_control::Reach::Tailnet),
                ] {
                    let blocked = reach.unavailable();
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {key}  "),
                            Style::default()
                                .fg(if blocked.is_some() { dim } else { selected })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{:<15}", reach.label()),
                            Style::default().fg(if blocked.is_some() { dim } else { text }),
                        ),
                        Span::styled(reach.describe(), Style::default().fg(dim)),
                    ]));
                    if let Some(why) = blocked {
                        lines.push(Line::from(Span::styled(
                            format!("     unavailable: {why}"),
                            Style::default().fg(hex_to_color(&theme.color_description)),
                        )));
                    }
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "A paired device can type into your agents.",
                    Style::default().fg(dim),
                )));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("Paired devices ({})", popup.devices.len()),
            Style::default().fg(text).add_modifier(Modifier::BOLD),
        )));

        if popup.devices.is_empty() {
            lines.push(Line::from(Span::styled(
                "  none yet",
                Style::default().fg(dim),
            )));
        } else {
            for (i, device) in popup.devices.iter().enumerate() {
                let marker = if i == popup.selected { "▸ " } else { "  " };
                let seen = device
                    .last_seen
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "never".to_string());
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{marker}{}", device.label),
                        Style::default().fg(if i == popup.selected { selected } else { text }),
                    ),
                    Span::styled(format!("  last seen {seen}"), Style::default().fg(dim)),
                ]));
            }
        }

        if let Some(ref message) = popup.message {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(selected),
            )));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            // Trimmed to fit the box, like the board's own footer: `r` still
            // reloads, it just lives in HELP rather than here. A footer that
            // runs off the edge advertises a key by half its name.
            if serving {
                "[s] stop  [x] revoke  [j/k] move  [Esc] close, keeps serving"
            } else {
                "[s] wifi  [t] tailnet  [x] revoke  [j/k] move  [Esc] close"
            },
            Style::default().fg(dim),
        )));

        // Sized from the longest line it will actually draw. `Paragraph` is
        // left unwrapped on purpose — wrapping would break the QR's rows into
        // nonsense — so anything wider than the box is silently truncated.
        //
        // Measuring the QR alone is not enough, and the shortfall is not
        // cosmetic: the pairing URL is longer than the QR is wide, and a code
        // missing its last characters is not a shorter code but an invalid
        // one. Clicking that link fails to pair and then reports "This device
        // is not authorised", which reads as a pairing bug rather than a
        // layout one.
        let content_width = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16;
        let width = (qr_width as u16 + 6)
            .max(content_width + 4)
            .max(MOBILE_POPUP_MIN_WIDTH)
            .min(area.width.saturating_sub(2));
        let body_height = qr_height as u16 + popup.devices.len().max(1) as u16 + 10;
        let height = body_height.min(area.height.saturating_sub(2));
        let rect = centered_rect_fixed_width(width, 100, area);
        let rect = Rect {
            x: rect.x,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width: rect.width.min(width),
            height,
        };

        frame.render_widget(Clear, rect);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(hex_to_color(&theme.color_popup_border)))
            .title(Span::styled(
                if serving {
                    " Mobile — serving "
                } else {
                    " Mobile "
                },
                Style::default()
                    .fg(hex_to_color(&theme.color_popup_header))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn handle_dep_graph_key(&mut self, key: crossterm::event::KeyEvent) -> Result<()> {
        let Some(popup) = self.state.dep_graph_popup.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.state.dep_graph_popup = None;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                Self::dep_graph_move_vertical(popup, 1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                Self::dep_graph_move_vertical(popup, -1);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                Self::dep_graph_move_horizontal(popup, 1);
            }
            KeyCode::Char('h') | KeyCode::Left => {
                Self::dep_graph_move_horizontal(popup, -1);
            }
            KeyCode::Char(' ') => {
                // Toggle mark on the selected node, only if it is unblocked.
                if let Some(node) = popup.graph.nodes.get(popup.selected) {
                    if node.unblocked {
                        let id = node.task_id.clone();
                        if !popup.marked.remove(&id) {
                            popup.marked.insert(id);
                        }
                    }
                }
            }
            KeyCode::Char('a') => {
                // Mark all unblocked nodes.
                for id in popup.graph.unblocked_ids() {
                    popup.marked.insert(id);
                }
            }
            KeyCode::Char('c') => {
                popup.marked.clear();
            }
            KeyCode::Enter => {
                // Collect targets: marked nodes, or the selected node if nothing
                // is marked and it is unblocked.
                let mut targets: Vec<String> = popup
                    .graph
                    .nodes
                    .iter()
                    .filter(|n| n.unblocked && popup.marked.contains(&n.task_id))
                    .map(|n| n.task_id.clone())
                    .collect();
                if targets.is_empty() {
                    if let Some(node) = popup.graph.nodes.get(popup.selected) {
                        if node.unblocked {
                            targets.push(node.task_id.clone());
                        }
                    }
                }
                if targets.is_empty() {
                    self.state.warning_message = Some((
                        "No unblocked tasks selected — press Space to mark one".to_string(),
                        Instant::now(),
                    ));
                    return Ok(());
                }
                self.state.dep_graph_popup = None;
                self.batch_move_unblocked(targets)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Move the cursor up/down within the current level (column).
    fn dep_graph_move_vertical(popup: &mut DepGraphPopup, delta: i32) {
        let Some(node) = popup.graph.nodes.get(popup.selected) else {
            return;
        };
        let level = node.level;
        let Some(col) = popup.graph.levels.get(level) else {
            return;
        };
        let pos = col.iter().position(|&i| i == popup.selected).unwrap_or(0);
        let new_pos = (pos as i32 + delta).clamp(0, col.len() as i32 - 1) as usize;
        if let Some(&idx) = col.get(new_pos) {
            popup.selected = idx;
        }
    }

    /// Move the cursor left/right across levels, keeping a similar row position.
    fn dep_graph_move_horizontal(popup: &mut DepGraphPopup, delta: i32) {
        let Some(node) = popup.graph.nodes.get(popup.selected) else {
            return;
        };
        let level = node.level;
        let cur_pos = popup
            .graph
            .levels
            .get(level)
            .and_then(|col| col.iter().position(|&i| i == popup.selected))
            .unwrap_or(0);
        let new_level = (level as i32 + delta).clamp(0, popup.graph.level_count() as i32 - 1);
        if new_level < 0 {
            return;
        }
        let new_level = new_level as usize;
        if let Some(col) = popup.graph.levels.get(new_level) {
            if !col.is_empty() {
                let new_pos = cur_pos.min(col.len() - 1);
                popup.selected = col[new_pos];
            }
        }
        // Scrolling is handled by the draw pass, which re-clamps `scroll_levels`
        // each frame to keep the selected node on screen.
    }

    /// Enqueue unblocked tasks for serialized worktree setup, then kick off the first.
    fn batch_move_unblocked(&mut self, task_ids: Vec<String>) -> Result<()> {
        for id in task_ids {
            self.enqueue_setup(&id, SetupIntent::PluginDefault, None);
        }
        self.try_start_next_queued_setup()
    }

    /// Queue a Backlog task for the setup slot, unless it is already waiting.
    ///
    /// Deduplicated on the task rather than on the pair: a task queued twice
    /// with different intents is a caller changing its mind, and running the
    /// first one and then the second would set the worktree up twice. The
    /// duplicate's request is resolved rather than dropped, so a caller polling
    /// it is not left waiting on a row nothing will ever touch.
    fn enqueue_setup(&mut self, task_id: &str, intent: SetupIntent, request_id: Option<String>) {
        if self.state.setup_queue.iter().any(|q| q.task_id == task_id) {
            if let (Some(db), Some(rid)) = (&self.state.db, request_id) {
                let _ = db.mark_transition_processed(
                    &rid,
                    Some("Task is already queued for worktree setup"),
                );
            }
            return;
        }
        self.state.setup_queue.push_back(QueuedSetup {
            task_id: task_id.to_string(),
            intent,
            request_id,
        });
    }

    /// If no worktree setup is currently running, start the next queued batch task.
    /// Routes each task to research when its plugin supports it, else to planning.
    fn try_start_next_queued_setup(&mut self) -> Result<()> {
        // A setup is in progress — it will call back here when it completes.
        if self.state.setup_rx.is_some() {
            return Ok(());
        }
        while let Some(QueuedSetup {
            task_id,
            intent,
            request_id,
        }) = self.state.setup_queue.pop_front()
        {
            // Re-validate: the task may have changed status or deps since queuing.
            // A queued request outlives the state it was accepted against, so
            // each way of failing here has to resolve the request — dropping it
            // silently leaves a caller polling `pending` forever.
            let Some(db) = self.state.db.as_ref() else {
                self.resolve_queued_request(&request_id, Some("No project database"));
                continue;
            };
            let Some(task) = db.get_task(&task_id).ok().flatten() else {
                self.resolve_queued_request(&request_id, Some("Task no longer exists"));
                continue;
            };
            if task.status != TaskStatus::Backlog {
                self.resolve_queued_request(
                    &request_id,
                    Some(&format!(
                        "Task left Backlog while queued (now: {})",
                        task.status.as_str()
                    )),
                );
                continue;
            }
            if !db.deps_satisfied(&task) {
                self.resolve_queued_request(
                    &request_id,
                    Some("Cannot advance task: dependencies not in Review/Done"),
                );
                continue;
            }

            let intent = match intent {
                // Prefer research if the plugin defines a research/preresearch command.
                SetupIntent::PluginDefault => {
                    let plugin = self.load_task_plugin(&task);
                    let has_research_cmd = plugin.as_ref().is_some_and(|p| {
                        p.commands.research.is_some() || p.commands.preresearch.is_some()
                    });
                    if has_research_cmd {
                        SetupIntent::Research
                    } else {
                        SetupIntent::Planning
                    }
                }
                explicit => explicit,
            };

            // A failure here belongs to this request, not to the drain: taking
            // `?` would abandon everything queued behind it and leave every one
            // of their requests pending.
            let started = match intent {
                SetupIntent::Research => self.start_research(&task_id, false),
                // Degrades to a plain start if the session vanished while queued.
                SetupIntent::RestartResearch => {
                    self.start_research(&task_id, task.session_name.is_some())
                }
                SetupIntent::Planning => self.start_planning_from_backlog(&task_id),
                SetupIntent::Running => self.move_backlog_to_running_by_id(&task_id),
                SetupIntent::PluginDefault => unreachable!("resolved above"),
            };
            match started {
                Ok(()) => self.resolve_queued_request(&request_id, None),
                Err(e) => self.resolve_queued_request(&request_id, Some(&e.to_string())),
            }

            // start_research / start_planning_from_backlog set setup_rx when they
            // spawn a background setup. If so, stop draining — the completion
            // handler will resume the queue. If not (no-op), keep draining.
            if self.state.setup_rx.is_some() {
                break;
            }
        }
        self.refresh_tasks()?;
        Ok(())
    }

    /// Queue a Backlog task's setup and try to start it now.
    ///
    /// Every Backlog transition from MCP comes through here, whether or not the
    /// setup slot is free, so the queue is the single ordering authority and no
    /// transition is rejected for arriving while the slot is busy. A rejection
    /// there would be invisible: `move_task` has already answered `queued`, and
    /// nothing would retry the task.
    fn queue_backlog_setup(
        &mut self,
        req: &TransitionRequest,
        intent: SetupIntent,
    ) -> Result<TransitionOutcome> {
        self.enqueue_setup(&req.task_id, intent, Some(req.id.clone()));
        self.try_start_next_queued_setup()?;
        Ok(TransitionOutcome::Queued)
    }

    /// Mark a queued request's transition row processed, if it came from one.
    ///
    /// `TransitionOutcome::Queued` defers the marking to here, so this is the
    /// only place a setup queued from MCP stops reporting `pending`.
    fn resolve_queued_request(&self, request_id: &Option<String>, error: Option<&str>) {
        if let (Some(db), Some(rid)) = (&self.state.db, request_id) {
            let _ = db.mark_transition_processed(rid, error);
        }
    }

    /// Move a Backlog task into Planning (the planning fallback for plugins with
    /// no research phase). Mirrors `move_task_right`'s Backlog→Planning branch.
    fn start_planning_from_backlog(&mut self, task_id: &str) -> Result<()> {
        if self.state.setup_rx.is_some() {
            return Ok(());
        }
        let (mut task, project_path) = match (
            self.state
                .db
                .as_ref()
                .and_then(|db| db.get_task(task_id).ok().flatten()),
            self.state.project_path.clone(),
        ) {
            (Some(t), Some(p)) => (t, p),
            _ => return Ok(()),
        };
        if task.status != TaskStatus::Backlog {
            return Ok(());
        }
        let handled = self.transition_to_planning(&mut task, &project_path)?;
        if !handled {
            task.status = TaskStatus::Planning;
            task.updated_at = chrono::Utc::now();
            task.escalation_note = None;
            if let Some(db) = &self.state.db {
                db.update_task(&task)?;
            }
            self.state.stuck_task_notified.remove(&task.id);
            self.state.stuck_task_idle_since.remove(&task.id);
            self.state.phase_status_cache.remove(&task.id);
        }
        Ok(())
    }

    /// Move task directly from Backlog to Running (skip Planning)
    fn move_backlog_to_running(&mut self) -> Result<()> {
        let task_id = match self.state.board.selected_task() {
            Some(t) if t.status == TaskStatus::Backlog => t.id.clone(),
            _ => return Ok(()),
        };
        self.move_backlog_to_running_by_id(&task_id)
    }

    fn move_backlog_to_running_by_id(&mut self, task_id: &str) -> Result<()> {
        // Don't start if a setup is already in progress
        if self.state.setup_rx.is_some() {
            anyhow::bail!("Another task setup is already in progress, try again shortly");
        }

        let (mut task, project_path) = match (
            self.state
                .db
                .as_ref()
                .and_then(|db| db.get_task(task_id).ok().flatten()),
            self.state.project_path.clone(),
        ) {
            (Some(t), Some(p)) => (t, p),
            _ => return Ok(()),
        };

        if task.status != TaskStatus::Backlog {
            anyhow::bail!(
                "Task must be in Backlog to move to Running (current: {})",
                task.status.as_str()
            );
        }
        if self.refuse_epic_transition(&task) {
            return Ok(());
        }

        // Block when dependencies are not satisfied
        if let Some(db) = &self.state.db {
            if !db.deps_satisfied(&task) {
                self.state.warning_message = Some((
                    "Dependencies not in Review/Done — cannot start task".to_string(),
                    Instant::now(),
                ));
                return Ok(());
            }
        }

        // Stamp plugin on task before checking research requirement
        if task.plugin.is_none() {
            task.plugin = self.state.config.workflow_plugin.clone();
        }

        // Block if running phase doesn't accept {task} and no prior phase artifact exists
        let plugin_check = self.load_task_plugin(&task);
        if plugin_check
            .as_ref()
            .is_some_and(|p| !p.phase_accepts_task("running"))
        {
            let has_prior = task.worktree_path.as_ref().is_some_and(|wt| {
                research_artifact_exists(wt, &task.id, &plugin_check)
                    || phase_artifact_exists(wt, TaskStatus::Planning, &plugin_check, task.cycle)
            });
            if !has_prior {
                self.state.warning_message = Some((
                    "Research or planning phase required first".to_string(),
                    std::time::Instant::now(),
                ));
                return Ok(());
            }
        }

        // Build prompt - skip planning, go straight to implementation
        let task_content = task.content_text();

        let plugin_name = task.plugin.clone();
        let plugin = self.load_task_plugin(&task);
        let running_agent = phase_agent(&self.state.config, &task, "running").to_string();
        let prompt = resolve_prompt(&plugin, "running", &task_content, &task.id, task.cycle);
        let skill_cmd = resolve_skill_command(
            &plugin,
            "running",
            &running_agent,
            &task_content,
            task.cycle,
            &task.id,
            true,
        );
        // Verbatim variant for the launch lane — see the planning path above.
        let skill_cmd_launch = resolve_skill_command(
            &plugin,
            "running",
            &running_agent,
            &task_content,
            task.cycle,
            &task.id,
            false,
        );
        let prompt_trigger = resolve_prompt_trigger(&plugin, "running");
        let auto_dismiss = plugin
            .as_ref()
            .map_or_else(Vec::new, |p| p.auto_dismiss.clone());
        let clear_context_on_advance = plugin.as_ref().is_some_and(|p| p.clear_context_on_advance);

        // If a live session already exists (e.g. from a prior research/planning phase),
        // reuse it instead of creating a duplicate tmux window.
        let has_live_session = task_has_live_session(&task, self.state.tmux_ops.as_ref());
        if has_live_session {
            let target = task.session_name.clone().unwrap();
            let (agent_switch_agent, agent_switch) =
                needs_agent_switch(&self.state.config, &task, "running");
            spawn_send_to_agent(
                Arc::clone(&self.state.tmux_ops),
                Arc::clone(&self.state.agent_registry),
                task.id.clone(),
                self.state.config.agent_hooks,
                self.state.config.auto_trust,
                target,
                task.agent.clone(),
                agent_switch_agent.clone(),
                agent_switch,
                skill_cmd,
                skill_cmd_launch,
                prompt,
                prompt_trigger,
                task_content,
                auto_dismiss,
                task.worktree_path.clone(),
                project_path.clone(),
                plugin,
                self.task_profile_env(&task),
            );
            task.agent = agent_switch_agent;
            task.status = TaskStatus::Running;
            task.updated_at = chrono::Utc::now();
            if let Some(db) = &self.state.db {
                db.update_task(&task)?;
            }
            self.refresh_tasks()?;
            return Ok(());
        }

        let project_name = self.state.project_name.clone();
        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let git_ops = Arc::clone(&self.state.git_ops);
        let agent_ops = self.state.agent_registry.get(&running_agent);
        let task_id = task.id.clone();
        let task_title = task.title.clone();
        let running_agent_clone = running_agent.clone();

        let (tx, rx) = mpsc::channel();
        self.state.setup_rx = Some(rx);

        let auto_trust = self.state.config.auto_trust;
        let setup = self.setup_params(
            &task,
            &running_agent,
            &plugin,
            &project_path,
            prompt.clone(),
            skill_cmd_launch,
        );
        std::thread::spawn(move || {
            let mut tmp_task = Task::new(&task_title, &running_agent_clone, &project_name);
            tmp_task.id = task_id.clone();
            tmp_task.plugin = plugin_name.clone();

            let result = setup_task_worktree(
                &mut tmp_task,
                &setup,
                tmux_ops.as_ref(),
                git_ops.as_ref(),
                agent_ops.as_ref(),
            );

            match result {
                Ok(WorktreeSetup {
                    target,
                    launched_with_prompt,
                    warning,
                }) => {
                    let _ = tx.send(SetupResult {
                        task_id: task_id.clone(),
                        session_name: tmp_task.session_name.unwrap_or_default(),
                        worktree_path: tmp_task.worktree_path.unwrap_or_default(),
                        branch_name: tmp_task.branch_name.unwrap_or_default(),
                        new_status: Some(TaskStatus::Running),
                        agent: running_agent_clone.clone(),
                        plugin: plugin_name,
                        warning,
                        profile: setup.profile.clone(),
                        error: None,
                    });

                    // Skip the whole send-after-ready dance when the agent was
                    // launched with the opening message already in argv.
                    if launched_with_prompt {
                        // nothing to send
                    } else if let Some(target) = wait_for_agent_ready(
                        &tmux_ops,
                        &target,
                        Some(&running_agent_clone),
                        auto_trust,
                    ) {
                        send_skill_and_prompt(
                            &tmux_ops,
                            &target,
                            &skill_cmd,
                            &prompt,
                            &prompt_trigger,
                            &task_content,
                            &running_agent_clone,
                            &auto_dismiss,
                            clear_context_on_advance,
                        );
                    }
                }
                Err(e) => {
                    let _ = tx.send(SetupResult {
                        task_id,
                        session_name: String::new(),
                        worktree_path: String::new(),
                        branch_name: String::new(),
                        new_status: None,
                        agent: running_agent_clone,
                        plugin: plugin_name,
                        warning: None,
                        profile: None,
                        error: Some(format!("Running setup failed: {}", e)),
                    });
                }
            }
        });

        Ok(())
    }

    /// Move task from Review back to Running (only allowed transition backwards)
    /// The tmux window should still be open from when it was in Running state
    fn move_review_to_running(&mut self, task_id: &str) -> Result<()> {
        if let (Some(db), Some(_project_path)) = (&self.state.db, &self.state.project_path) {
            if let Some(mut task) = db.get_task(task_id)? {
                if task.status != TaskStatus::Review {
                    return Ok(());
                }

                mark_reviewed_point(&task);

                // Switch agent if running phase uses a different agent than review
                let (running_agent, agent_switch) =
                    needs_agent_switch(&self.state.config, &task, "running");
                if agent_switch {
                    if let Some(session_name) = &task.session_name {
                        let session_clone = session_name.clone();
                        let hook_task_id = task.id.clone();
                        let tmux_ops = Arc::clone(&self.state.tmux_ops);
                        let agent_registry = Arc::clone(&self.state.agent_registry);
                        let running_agent_clone = running_agent.clone();
                        let current_agent_clone = task.agent.clone();
                        let wt_path = task.worktree_path.clone();
                        let profile_env = self.task_profile_env(&task);
                        std::thread::spawn(move || {
                            let agent_ops = agent_registry.get(&running_agent_clone);
                            ensure_window_or_recover(
                                tmux_ops.as_ref(),
                                &session_clone,
                                agent_ops.as_ref(),
                                wt_path.as_deref(),
                                &hook_task_id,
                                &profile_env,
                            );
                            let new_cmd = agent_ops.build_interactive_command("");
                            switch_agent_in_tmux(
                                tmux_ops.as_ref(),
                                &session_clone,
                                &current_agent_clone,
                                &new_cmd,
                            );
                        });
                    }
                }

                task.agent = running_agent;
                task.status = TaskStatus::Running;
                task.updated_at = chrono::Utc::now();
                db.update_task(&task)?;
                self.refresh_tasks()?;
            }
        }
        Ok(())
    }

    fn move_review_to_planning(&mut self, task_id: &str) -> Result<()> {
        if let (Some(db), Some(_project_path)) = (&self.state.db, &self.state.project_path) {
            if let Some(mut task) = db.get_task(task_id)? {
                if task.status != TaskStatus::Review {
                    return Ok(());
                }

                // Increment cycle counter for the next phase
                task.cycle += 1;

                // Switch agent if planning phase uses a different agent than review
                let (planning_agent, agent_switch) =
                    needs_agent_switch(&self.state.config, &task, "planning");
                let plugin = self.load_task_plugin(&task);

                // Resolve skill command and prompt for the new planning phase
                let task_content = task
                    .description
                    .as_deref()
                    .unwrap_or(&task.title)
                    .to_string();
                let skill_cmd = resolve_skill_command(
                    &plugin,
                    "planning",
                    &planning_agent,
                    &task_content,
                    task.cycle,
                    &task.id,
                    true,
                );
                // An agent switch launches a new process, so it can take the message
                // in argv — and that path keeps the task's own line structure.
                // Only the send-after-ready fallback needs the flattened form.
                let skill_cmd_launch = resolve_skill_command(
                    &plugin,
                    "planning",
                    &planning_agent,
                    &task_content,
                    task.cycle,
                    &task.id,
                    false,
                );
                let prompt =
                    resolve_prompt(&plugin, "planning", &task_content, &task.id, task.cycle);
                let prompt_trigger = resolve_prompt_trigger(&plugin, "planning");

                if let Some(session_name) = &task.session_name {
                    let session_clone = session_name.clone();
                    let hook_task_id = task.id.clone();
                    let tmux_ops = Arc::clone(&self.state.tmux_ops);
                    let agent_registry = Arc::clone(&self.state.agent_registry);
                    let planning_agent_clone = planning_agent.clone();
                    let current_agent_clone = task.agent.clone();
                    let task_content_clone = task_content.clone();
                    let skill_cmd_launch = skill_cmd_launch.clone();
                    let auto_dismiss = plugin
                        .as_ref()
                        .map_or_else(Vec::new, |p| p.auto_dismiss.clone());
                    let wt_path = task.worktree_path.clone();
                    let profile_env = self.task_profile_env(&task);
                    let auto_trust = self.state.config.auto_trust;
                    std::thread::spawn(move || {
                        let agent_ops = agent_registry.get(&planning_agent_clone);
                        // Recover window if it was lost
                        ensure_window_or_recover(
                            tmux_ops.as_ref(),
                            &session_clone,
                            agent_ops.as_ref(),
                            wt_path.as_deref(),
                            &hook_task_id,
                            &profile_env,
                        );
                        // An agent switch starts a *new process*, so it takes the
                        // opening message in argv exactly like a first launch —
                        // same act, just into an existing window. A same-agent
                        // advance cannot: that process is already running.
                        let mut delivered_at_launch = false;
                        if agent_switch {
                            let launch_text =
                                compose_launch_text(skill_cmd_launch.as_deref(), &prompt);
                            delivered_at_launch = agent::spec::can_launch_with_prompt(
                                agent_ops.prompt_injection(),
                                &launch_text,
                            );
                            let new_cmd =
                                agent_ops.build_interactive_command(if delivered_at_launch {
                                    &launch_text
                                } else {
                                    ""
                                });
                            switch_agent_in_tmux(
                                tmux_ops.as_ref(),
                                &session_clone,
                                &current_agent_clone,
                                &new_cmd,
                            );
                            if !delivered_at_launch {
                                // The *new* agent is what has to become ready.
                                let _ = wait_for_agent_ready(
                                    &tmux_ops,
                                    &session_clone,
                                    Some(&planning_agent_clone),
                                    auto_trust,
                                );
                            }
                        }
                        if !delivered_at_launch {
                            send_skill_and_prompt(
                                &tmux_ops,
                                &session_clone,
                                &skill_cmd,
                                &prompt,
                                &prompt_trigger,
                                &task_content_clone,
                                &planning_agent_clone,
                                &auto_dismiss,
                                false,
                            );
                        }
                    });
                }

                task.agent = planning_agent;
                task.status = TaskStatus::Planning;
                task.updated_at = chrono::Utc::now();
                db.update_task(&task)?;
                self.refresh_tasks()?;
            }
        }
        Ok(())
    }

    fn move_running_to_planning(&mut self, task_id: &str) -> Result<()> {
        if let (Some(db), Some(_project_path)) = (&self.state.db, &self.state.project_path) {
            if let Some(mut task) = db.get_task(task_id)? {
                if task.status != TaskStatus::Running {
                    return Ok(());
                }

                // Switch agent if planning phase uses a different agent than running
                let (planning_agent, agent_switch) =
                    needs_agent_switch(&self.state.config, &task, "planning");
                if agent_switch {
                    if let Some(session_name) = &task.session_name {
                        let session_clone = session_name.clone();
                        let hook_task_id = task.id.clone();
                        let tmux_ops = Arc::clone(&self.state.tmux_ops);
                        let agent_registry = Arc::clone(&self.state.agent_registry);
                        let planning_agent_clone = planning_agent.clone();
                        let current_agent_clone = task.agent.clone();
                        let wt_path = task.worktree_path.clone();
                        let profile_env = self.task_profile_env(&task);
                        std::thread::spawn(move || {
                            let agent_ops = agent_registry.get(&planning_agent_clone);
                            ensure_window_or_recover(
                                tmux_ops.as_ref(),
                                &session_clone,
                                agent_ops.as_ref(),
                                wt_path.as_deref(),
                                &hook_task_id,
                                &profile_env,
                            );
                            let new_cmd = agent_ops.build_interactive_command("");
                            switch_agent_in_tmux(
                                tmux_ops.as_ref(),
                                &session_clone,
                                &current_agent_clone,
                                &new_cmd,
                            );
                        });
                    }
                }

                task.agent = planning_agent;
                task.status = TaskStatus::Planning;
                task.updated_at = chrono::Utc::now();
                db.update_task(&task)?;
                self.refresh_tasks()?;
            }
        }
        Ok(())
    }

    // === MCP Transition Request Processing ===

    /// Poll the transition_requests table for unprocessed requests and execute them.
    fn process_transition_requests(&mut self) -> Result<()> {
        let instance_id = self.state.instance_id.clone();

        // Recover anything a previous TUI claimed and never finished, before
        // reading the queue, so a reclaimed request is drained in this same
        // pass. Done here rather than only at startup: a TUI that dies mid-run
        // strands its queue, and the recovery should not wait for whenever
        // someone next launches agtx.
        if let Some(db) = self.state.db.as_ref() {
            match db.reclaim_stale_transition_requests(&instance_id, RECLAIM_CLAIMS_AFTER) {
                Ok(n) if n > 0 => {
                    tracing::info!(
                        count = n,
                        "Reclaimed transition requests from a dead instance"
                    )
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "Failed to reclaim transition requests"),
            }
        }

        // `self.state.db` is re-borrowed per use site to avoid holding it across `&mut self`.
        let pending = match self.state.db.as_ref() {
            Some(db) => db.get_pending_transition_requests()?,
            None => return Ok(()),
        };
        if pending.is_empty() {
            return Ok(());
        }
        let instance_id = self.state.instance_id.clone();

        for req in pending {
            let claimed = self
                .state
                .db
                .as_ref()
                .map(|db| db.claim_transition_request(&req.id, &instance_id))
                .and_then(Result::ok)
                .unwrap_or(false);
            if !claimed {
                continue;
            }

            let result = self.execute_transition_request(&req);
            if let Some(db) = &self.state.db {
                let _ = match &result {
                    // A queued setup stays claimed and unprocessed; the drain
                    // marks it when the slot frees up and it actually starts.
                    Ok(TransitionOutcome::Queued) => Ok(()),
                    Ok(TransitionOutcome::Applied) => db.mark_transition_processed(&req.id, None),
                    Err(e) => db.mark_transition_processed(&req.id, Some(&e.to_string())),
                };
            }
            self.refresh_tasks()?;
        }

        // Periodically clean up old processed requests
        if let Some(db) = &self.state.db {
            let _ = db.cleanup_old_transition_requests();
        }

        Ok(())
    }

    fn execute_transition_request(&mut self, req: &TransitionRequest) -> Result<TransitionOutcome> {
        tracing::info!(
            task_id = %req.task_id,
            action = %req.action,
            "Processing transition request"
        );

        let Some(db) = &self.state.db else {
            anyhow::bail!("No project database");
        };
        let Some(project_path) = self.state.project_path.clone() else {
            anyhow::bail!("No project path");
        };

        let mut task = db
            .get_task(&req.task_id)?
            .ok_or_else(|| anyhow::anyhow!("Task not found: {}", req.task_id))?;

        // Recheck when the queue is drained: an agent may have written more
        // work since the phone rendered the card or submitted the request.
        //
        // **Every** action that can reach Done must be listed here, because
        // reaching Done deletes the worktree and `has_changes` reads
        // `git status --porcelain`, which counts *untracked* files. An agent
        // that wrote its work and never ran `git commit` has all of it here and
        // nowhere else, so a route to Done missing from this list merges an
        // empty branch and then deletes the work — a silent data-loss bug, not a
        // missing check. `move_forward` is listed so a stale request cannot be a
        // way around it.
        if task.status == TaskStatus::Review
            && matches!(
                req.action.as_str(),
                "move_to_done" | "move_to_done_and_merge" | "move_forward"
            )
            && task
                .worktree_path
                .as_ref()
                .is_some_and(|wt| self.state.git_ops.has_changes(Path::new(wt)))
        {
            anyhow::bail!("Uncommitted changes prevent moving this task to Done. Commit or resolve them first.");
        }

        // Block forward transitions when dependencies are not satisfied
        let is_forward = matches!(
            req.action.as_str(),
            "move_forward" | "move_to_planning" | "move_to_running" | "research"
        );
        if is_forward && task.status == TaskStatus::Backlog && !db.deps_satisfied(&task) {
            anyhow::bail!("Cannot advance task: dependencies not in Review/Done");
        }

        match req.action.as_str() {
            "research" => {
                if task.status != TaskStatus::Backlog {
                    anyhow::bail!(
                        "Task must be in Backlog to start research (current: {})",
                        task.status.as_str()
                    );
                }
                // The request is the explicit ask: no confirmation, unlike `R`.
                let intent = if task.session_name.is_some() {
                    SetupIntent::RestartResearch
                } else {
                    SetupIntent::Research
                };
                return self.queue_backlog_setup(req, intent);
            }
            "move_forward" => {
                if task.status == TaskStatus::Backlog {
                    return self.queue_backlog_setup(req, SetupIntent::Planning);
                }
                self.execute_forward_transition(&mut task, &project_path)?;
            }
            "move_to_planning" => {
                if task.status != TaskStatus::Backlog {
                    anyhow::bail!(
                        "Task must be in Backlog to move to Planning (current: {})",
                        task.status.as_str()
                    );
                }
                return self.queue_backlog_setup(req, SetupIntent::Planning);
            }
            "move_to_running" => {
                if task.status != TaskStatus::Planning && task.status != TaskStatus::Backlog {
                    anyhow::bail!(
                        "Task must be in Backlog or Planning to move to Running (current: {})",
                        task.status.as_str()
                    );
                }
                if task.status == TaskStatus::Backlog {
                    return self.queue_backlog_setup(req, SetupIntent::Running);
                }
                self.execute_forward_transition(&mut task, &project_path)?;
            }
            "move_to_review" => {
                if task.status != TaskStatus::Running {
                    anyhow::bail!(
                        "Task must be in Running to move to Review (current: {})",
                        task.status.as_str()
                    );
                }
                self.enter_review(&mut task)?;
            }
            "move_to_done" => {
                if task.status != TaskStatus::Review {
                    anyhow::bail!(
                        "Task must be in Review to move to Done (current: {})",
                        task.status.as_str()
                    );
                }
                self.force_move_to_done(&task.id)?;
            }
            "move_to_done_and_merge" => {
                if task.status != TaskStatus::Review {
                    // Names the action asked for, and — for the state this
                    // actually gets asked from — what to do about it. A resume
                    // puts a task back in Running, and trying to merge straight
                    // afterwards is the common way a caller lands here.
                    let fix = if task.status == TaskStatus::Running {
                        " Move it forward to Review first."
                    } else {
                        ""
                    };
                    anyhow::bail!(
                        "Task must be in Review to merge and move to Done (current: {}).{}",
                        task.status.as_str(),
                        fix
                    );
                }
                self.merge_then_done(&task, &project_path)?;
            }
            "resume" => {
                if task.status != TaskStatus::Review {
                    anyhow::bail!(
                        "Task must be in Review to resume (current: {})",
                        task.status.as_str()
                    );
                }
                self.move_review_to_running(&req.task_id)?;
            }
            "escalate_to_user" => {
                if !matches!(task.status, TaskStatus::Planning | TaskStatus::Running) {
                    anyhow::bail!(
                        "escalate_to_user is only valid for Planning or Running tasks (current: {})",
                        task.status.as_str()
                    );
                }
                task.escalation_note = req
                    .reason
                    .clone()
                    .or_else(|| Some("Needs attention".to_string()));
                task.updated_at = chrono::Utc::now();
                if let Some(db) = &self.state.db {
                    db.update_task(&task)?;
                }
                self.refresh_tasks()?;
            }
            other => {
                anyhow::bail!("Unknown action: {}", other);
            }
        }

        Ok(TransitionOutcome::Applied)
    }

    /// Execute a forward transition (next column), mirroring move_task_right logic.
    fn execute_forward_transition(&mut self, task: &mut Task, project_path: &Path) -> Result<()> {
        let next_status = match task.status {
            TaskStatus::Backlog => TaskStatus::Planning,
            TaskStatus::Planning => TaskStatus::Running,
            TaskStatus::Running => TaskStatus::Review,
            TaskStatus::Review => TaskStatus::Done,
            TaskStatus::Done => anyhow::bail!("Task is already Done"),
        };

        // Skip the phase-incomplete confirmation for MCP requests
        let handled = match (task.status, next_status) {
            (TaskStatus::Backlog, TaskStatus::Planning) => {
                self.transition_to_planning(task, project_path)?
            }
            (TaskStatus::Planning, TaskStatus::Running) => self.transition_to_running(task)?,
            (TaskStatus::Running, TaskStatus::Review) => {
                self.enter_review(task)?;
                return Ok(());
            }
            (TaskStatus::Review, TaskStatus::Done) => {
                self.force_move_to_done(&task.id)?;
                return Ok(());
            }
            _ => false,
        };

        if !handled {
            task.status = next_status;
            task.updated_at = chrono::Utc::now();
            if let Some(db) = &self.state.db {
                db.update_task(task)?;
            }
        }

        Ok(())
    }

    /// Merge a Review task's branch into its base, then move it to Done.
    ///
    /// The two halves are one action because doing them separately loses the
    /// only chance to keep the worktree: Done removes it, and a conflict is
    /// resolved by the task's own agent, in that worktree, against the branch it
    /// has been working on. So a conflict leaves the task exactly where it was —
    /// in Review, with its session alive — and hands the work to the agent that
    /// is already there.
    ///
    /// Merging is synchronous, unlike the cleanup that follows it. Done is
    /// reversible in the sense that matters (the branch survives); a merge
    /// commit in the user's checkout is not, so its outcome has to be known
    /// before the task's status is changed to match.
    fn merge_then_done(&mut self, task: &Task, _project_path: &Path) -> Result<()> {
        let Some(branch) = task.branch_name.clone() else {
            anyhow::bail!("Task has no branch to merge");
        };
        // The branch lives in the task's repository, which in a workspace is not
        // the board root.
        let repo_root = self.task_repo_root(task);
        let project_path = repo_root.as_path();
        // The recorded base is a revision (`origin/main` is a fine thing to cut
        // a worktree from); the merge lands on a branch, which is a name.
        let base_rev = match task.base_branch.as_deref() {
            Some(b) if !b.trim().is_empty() => b.trim().to_string(),
            _ => crate::git::detect_main_branch(project_path)?,
        };
        let base = crate::git::base_branch_name(project_path, &base_rev);
        let nothing_to_merge = || {
            anyhow::anyhow!(
                "Branch '{branch}' has no commits — nothing to merge into '{base}', \
                 and the task stays in Review. If the agent wrote files, they are \
                 uncommitted in the worktree and would be destroyed by Done: tell it \
                 to commit, then retry."
            )
        };
        // Measured against the revision the branch was cut from: a local base
        // that is behind it would otherwise count the upstream commits the
        // branch inherited as the task's own, and an empty branch would merge.
        if base != base_rev && crate::git::commits_ahead(project_path, &base_rev, &branch)? == 0 {
            return Err(nothing_to_merge());
        }

        let message = format!("Merge task '{}' ({})", task.title, branch);
        match crate::git::merge_task_branch(project_path, &base, &branch, &message)? {
            crate::git::MergeOutcome::Merged => {
                tracing::info!(task_id = %task.id, %branch, %base, "Merged task branch");
                self.force_move_to_done(&task.id)
            }
            crate::git::MergeOutcome::NothingToMerge => Err(nothing_to_merge()),
            crate::git::MergeOutcome::Conflicts(files) => {
                self.send_to_conflict_resolution(task, &base, &files)?;
                let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
                let more = files.len().saturating_sub(shown.len());
                anyhow::bail!(
                    "Branch '{}' conflicts with '{}' in {} file(s): {}{}. \
                     Task stays in Review; its agent was asked to resolve them. \
                     Retry once it reports done.",
                    branch,
                    base,
                    files.len(),
                    shown.join(", "),
                    if more > 0 {
                        format!(" (+{more} more)")
                    } else {
                        String::new()
                    }
                );
            }
            crate::git::MergeOutcome::Refused(why) => {
                anyhow::bail!(
                    "Cannot merge '{branch}' into '{base}': {why}. \
                     Nothing was changed."
                );
            }
        }
    }

    /// Hand a conflicting Review task to its own agent, and mark the card.
    ///
    /// The escalation note is set whether or not the agent could be reached: a
    /// conflict the caller cannot resolve is exactly what the user needs to see
    /// on the board, and a task whose session has already exited is the case
    /// where that matters most.
    fn send_to_conflict_resolution(
        &mut self,
        task: &Task,
        base: &str,
        files: &[String],
    ) -> Result<()> {
        if let Some(db) = &self.state.db {
            if let Some(mut t) = db.get_task(&task.id)? {
                t.escalation_note = Some(format!(
                    "Merge conflicts with {base} in {} file(s)",
                    files.len()
                ));
                t.updated_at = chrono::Utc::now();
                db.update_task(&t)?;
            }
        }

        if let Some(session) = task.session_name.clone() {
            if self.state.tmux_ops.window_exists(&session).unwrap_or(false) {
                let skill_cmd =
                    skills::transform_plugin_command("/agtx:merge-conflicts", &task.agent);
                let prompt = format!(
                    "The feature branch has merge conflicts with {base} in: {}. \
                     Please resolve them now.",
                    files.join(", ")
                );
                let tmux_ops = Arc::clone(&self.state.tmux_ops);
                let agent_name = task.agent.clone();
                let worktree = task.worktree_path.clone();
                std::thread::spawn(move || {
                    // The skill merges inside the worktree; a hidden agtx file
                    // would make that merge abort.
                    if let Some(wt) = worktree {
                        task_resources::restore_hidden_agtx_files(Path::new(&wt));
                    }
                    send_skill_and_prompt(
                        &tmux_ops,
                        &session,
                        &skill_cmd,
                        &prompt,
                        &None,
                        "",
                        &agent_name,
                        &[],
                        false,
                    );
                });
            }
        }
        self.refresh_tasks()
    }

    /// Moves a Running task into Review and sends it the review skill/prompt.
    /// The one place a task enters Review: after the PR dialog (`n`), after a
    /// PR is created or pushed to, and for an MCP `move_to_review`. The row is
    /// written before the send, so a failed write sends nothing and
    /// `phase_entered_at` predates the review's artifact.
    fn enter_review(&mut self, task: &mut Task) -> Result<()> {
        let (review_agent, agent_switch) = needs_agent_switch(&self.state.config, task, "review");
        let running_agent = task.agent.clone();
        let plugin = self.load_task_plugin(task);
        let task_content = task.content_text();
        let skill_cmd = resolve_skill_command(
            &plugin,
            "review",
            &review_agent,
            &task_content,
            task.cycle,
            &task.id,
            true,
        );
        // Non-collapsed twin for the argv path (see `spawn_send_to_agent`).
        let skill_cmd_launch = resolve_skill_command(
            &plugin,
            "review",
            &review_agent,
            &task_content,
            task.cycle,
            &task.id,
            false,
        );
        let prompt = resolve_prompt(&plugin, "review", &task_content, &task.id, task.cycle);
        let prompt_trigger = resolve_prompt_trigger(&plugin, "review");
        let auto_dismiss = plugin
            .as_ref()
            .map_or_else(Vec::new, |p| p.auto_dismiss.clone());

        task.agent = review_agent.clone();
        task.status = TaskStatus::Review;
        task.updated_at = chrono::Utc::now();
        task.escalation_note = None;
        if let Some(db) = &self.state.db {
            db.update_task(task)?;
        }

        if let Some(session_name) = &task.session_name {
            spawn_send_to_agent(
                Arc::clone(&self.state.tmux_ops),
                Arc::clone(&self.state.agent_registry),
                task.id.clone(),
                self.state.config.agent_hooks,
                self.state.config.auto_trust,
                session_name.clone(),
                running_agent,
                review_agent,
                agent_switch,
                skill_cmd,
                skill_cmd_launch,
                prompt,
                prompt_trigger,
                task_content,
                auto_dismiss,
                task.worktree_path.clone(),
                self.state.project_path.clone().unwrap_or_default(),
                plugin,
                self.task_profile_env(task),
            );
        }

        // Clear the Running phase's context. Dropping the content hash restarts
        // the idle timer, so Running's idle time cannot trip the merge-conflict
        // check the moment the task lands in Review.
        self.state.stuck_task_notified.remove(&task.id);
        self.state.stuck_task_idle_since.remove(&task.id);
        self.state.phase_status_cache.remove(&task.id);
        self.state.pane_content_hashes.remove(&task.id);
        Ok(())
    }

    /// Toggle orchestrator agent: spawn if not running, view if running.
    fn toggle_orchestrator(&mut self) -> Result<()> {
        let project_path = match &self.state.project_path {
            Some(p) => p.clone(),
            None => {
                self.state.warning_message = Some((
                    "Orchestrator requires a project (not dashboard mode)".to_string(),
                    Instant::now(),
                ));
                return Ok(());
            }
        };

        let tmux_project_name = self.state.tmux_project_name.clone();
        let window_name = "orchestrator";
        let orch_target = format!("{}:{}", tmux_project_name, window_name);

        // If orchestrator is running, open the popup to view it
        if is_orchestrator_live(self.state.tmux_ops.as_ref(), &orch_target) {
            let first_time = self.state.orchestrator_session.as_deref() != Some(&orch_target);
            self.state.orchestrator_session = Some(orch_target.clone());

            if first_time {
                // Cross-instance reattach: verify ready, replay phase events (deduped).
                self.state
                    .orchestrator_ready
                    .store(false, Ordering::Release);
                if let Some(ref db) = self.state.db {
                    run_orchestrator_catchup(
                        db,
                        &self.state.board.tasks,
                        self.state.project_path.as_deref(),
                    );
                }
                let tmux_ops = Arc::clone(&self.state.tmux_ops);
                let ready_flag = Arc::clone(&self.state.orchestrator_ready);
                let target = orch_target.clone();
                let auto_trust = self.state.config.auto_trust;
                // The orchestrator runs the project's default agent, not
                // claude — pass its name so readiness detection uses its real
                // indicators.
                let agent_name = self.state.config.default_agent.clone();
                std::thread::spawn(move || {
                    if wait_for_agent_ready(
                        &tmux_ops,
                        &target,
                        Some(agent_name.as_str()),
                        auto_trust,
                    )
                    .is_some()
                    {
                        ready_flag.store(true, Ordering::Release);
                    }
                });
            }

            let mut popup = ShellPopup::new("Orchestrator".to_string(), orch_target.clone());
            if let Ok((_term_width, term_height)) = crossterm::terminal::size() {
                let pane_width = SHELL_POPUP_CONTENT_WIDTH;
                let popup_height =
                    (term_height as u32 * SHELL_POPUP_HEIGHT_PERCENT as u32 / 100) as u16;
                let pane_height = popup_height.saturating_sub(4);
                let _ = self
                    .state
                    .tmux_ops
                    .resize_window(&orch_target, pane_width, pane_height);
                popup.last_pane_size = Some((pane_width, pane_height));
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            let (content, metrics, cursor_line) =
                capture_tmux_pane_snapshot(&orch_target, 500, self.state.tmux_ops.as_ref());
            let lines = parse_ansi_to_lines(&content);
            popup.set_content(content, lines, cursor_line);
            popup.metrics = metrics;
            let _ = self.state.input_sink.flush();
            self.state.shell_popup = Some(popup);
            return Ok(());
        }

        if !kill_windows_by_name(self.state.tmux_ops.as_ref(), &orch_target) {
            self.state.warning_message = Some((
                format!(
                    "Could not clear lingering `{}` window; try `tmux -L {} kill-window -t {}`",
                    orch_target,
                    tmux::agent_server(),
                    orch_target,
                ),
                Instant::now(),
            ));
            return Ok(());
        }
        self.state.orchestrator_session = None;
        self.state
            .orchestrator_ready
            .store(false, Ordering::Release);

        // Spawn new orchestrator
        let default_agent = self.state.config.default_agent.clone();
        let agent = self.state.agent_registry.get(&default_agent);
        let project_path_str = project_path.to_string_lossy().to_string();

        let agtx_bin = crate::exe::agtx_binary_path()
            .to_string_lossy()
            .to_string();
        // MCP registration is agent-appropriate and self-cleaning: Claude
        // registers via `claude mcp add-json` inside the returned command
        // string; file-based agents get the entry merged into their config
        // file at the project root (this window's working directory) with the
        // restore chained after the launch. Both clean up on exit.
        let agent_cmd = agent.build_orchestrator_command(&agtx_bin, &project_path_str);
        let orchestrator_profile_env = match self.state.config.task_profile_env(None) {
            Ok(env) => env,
            Err(name) => {
                tracing::warn!(profile = %name, "Board profile is not defined; orchestrator uses the agent's default home");
                Vec::new()
            }
        };

        // Ensure project tmux session exists
        ensure_project_tmux_session(
            &tmux_project_name,
            &project_path,
            self.state.tmux_ops.as_ref(),
        );

        // Deploy the orchestrate skill before the agent starts so the first
        // launch on a fresh project sees it too.
        deploy_skill(
            &project_path,
            "agtx-orchestrate",
            skills::ORCHESTRATE_SKILL,
            &default_agent,
        );

        // Create orchestrator tmux window in the project root (no worktree)
        self.state.tmux_ops.create_window(
            &tmux_project_name,
            window_name,
            &project_path_str,
            Some(agent_cmd),
            false,
            // The orchestrator is not a task, so it reports no hook status.
            // It runs under the board's default profile: its MCP registration
            // (`claude mcp add-json`) and the cleanup on exit both write that
            // profile's config home.
            &orchestrator_profile_env,
        )?;

        self.state.orchestrator_session = Some(orch_target.clone());
        self.state
            .orchestrator_ready
            .store(false, Ordering::Release);

        // Open the popup immediately so the user can see the orchestrator starting
        let mut popup = ShellPopup::new("Orchestrator".to_string(), orch_target.clone());
        if let Ok((_term_width, term_height)) = crossterm::terminal::size() {
            let pane_width = SHELL_POPUP_CONTENT_WIDTH;
            let popup_height =
                (term_height as u32 * SHELL_POPUP_HEIGHT_PERCENT as u32 / 100) as u16;
            let pane_height = popup_height.saturating_sub(4);
            let _ = self
                .state
                .tmux_ops
                .resize_window(&orch_target, pane_width, pane_height);
            popup.last_pane_size = Some((pane_width, pane_height));
        }
        let (content, metrics, cursor_line) =
            capture_tmux_pane_snapshot(&orch_target, 500, self.state.tmux_ops.as_ref());
        let lines = parse_ansi_to_lines(&content);
        popup.set_content(content, lines, cursor_line);
        popup.metrics = metrics;
        let _ = self.state.input_sink.flush();
        self.state.shell_popup = Some(popup);

        if let Some(ref db) = self.state.db {
            run_orchestrator_catchup(
                db,
                &self.state.board.tasks,
                self.state.project_path.as_deref(),
            );
        }

        // Send the /agtx:orchestrate command once the agent is ready
        let skill_cmd = skills::transform_plugin_command("/agtx:orchestrate", &default_agent)
            .unwrap_or_else(|| "/agtx:orchestrate".to_string());
        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let ready_flag = Arc::clone(&self.state.orchestrator_ready);
        let target = orch_target;
        let auto_trust = self.state.config.auto_trust;
        std::thread::spawn(move || {
            if let Some(ready_target) =
                wait_for_agent_ready(&tmux_ops, &target, Some(&default_agent), auto_trust)
            {
                let _ = tmux_ops.send_keys(&ready_target, &skill_cmd);
                ready_flag.store(true, Ordering::Release);
            }
        });

        Ok(())
    }

    fn open_selected_task(&mut self) -> Result<()> {
        if let Some(task) = self.state.board.selected_task() {
            if let Some(window_name) = &task.session_name.clone() {
                // If the tmux window is gone, try to recover it before opening
                if !self
                    .state
                    .tmux_ops
                    .window_exists(window_name)
                    .unwrap_or(true)
                {
                    let agent_ops = self.state.agent_registry.get(&task.agent);
                    let project_path = self.state.project_path.as_deref().unwrap_or(Path::new("."));
                    let _ = recover_task_session(
                        task,
                        &self.state.tmux_project_name,
                        project_path,
                        self.state.tmux_ops.as_ref(),
                        agent_ops.as_ref(),
                        &self.task_profile_env(task),
                    );
                    // Clear stale phase status so it gets re-evaluated
                    self.state.phase_status_cache.remove(&task.id);
                    self.state.pane_content_hashes.remove(&task.id);
                }

                let task_id = task.id.clone();
                let escalation_note = task.escalation_note.clone();
                // Qualified, like the orchestrator popup's target: a bare window
                // name resolves inside whichever session the caller is bound to,
                // which is not necessarily this project's. See `pane_target`.
                let target = pane_target(&self.state.tmux_project_name, window_name);
                let mut popup = ShellPopup::new(task.title.clone(), target.clone());
                popup.task_id = Some(task_id);
                popup.escalation_note = escalation_note;

                // Resize tmux window to match popup dimensions (uses same constants as draw_shell_popup)
                if let Ok((_term_width, term_height)) = crossterm::terminal::size() {
                    let pane_width = SHELL_POPUP_CONTENT_WIDTH;
                    let popup_height =
                        (term_height as u32 * SHELL_POPUP_HEIGHT_PERCENT as u32 / 100) as u16;
                    let pane_height = popup_height.saturating_sub(4); // -4 for borders + header/footer

                    let _ = self
                        .state
                        .tmux_ops
                        .resize_window(&target, pane_width, pane_height);
                    popup.last_pane_size = Some((pane_width, pane_height));
                    // Give TUI apps (OpenCode, Gemini Ink) time to re-render after resize
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }

                // Capture initial content *and* the pane metrics, so the first
                // keypress already knows whether this pane has tmux scrollback.
                // Leaving them to the first refresh left a window in which
                // `has_scrollback()` fell back to its `true` default and the
                // scroll keys moved a buffer that could not move.
                let (content, metrics, cursor_line) =
                    capture_tmux_pane_snapshot(&target, 500, self.state.tmux_ops.as_ref());
                let lines = parse_ansi_to_lines(&content);
                popup.set_content(content, lines, cursor_line);
                popup.metrics = metrics;

                // A popup opening changes the target; nothing queued for the
                // previous one may follow it here.
                let _ = self.state.input_sink.flush();
                self.state.shell_popup = Some(popup);
            }
        }
        Ok(())
    }

    fn open_selected_task_fullscreen(&mut self) -> Result<()> {
        self.open_selected_task()?;
        if let Some(popup) = self.state.shell_popup.as_mut() {
            popup.fullscreen = true;
            if let Ok((width, height)) = crossterm::terminal::size() {
                let pane_size = (width.saturating_sub(2), height.saturating_sub(4));
                let _ =
                    self.state
                        .tmux_ops
                        .resize_window(&popup.window_name, pane_size.0, pane_size.1);
                popup.last_pane_size = Some(pane_size);
            }
        }
        Ok(())
    }

    /// Re-read whether the open project is a workspace, and its repositories.
    /// Cheap — one `read_dir` — but not per tick: on open and on a sidebar
    /// refresh.
    fn reload_workspace(&mut self) {
        self.state.workspace = self
            .state
            .project_path
            .as_deref()
            .and_then(crate::workspace::Workspace::load);
        let keep = match (&self.state.workspace, &self.state.repo_filter) {
            (Some(ws), Some(rel)) => ws.repo(rel).is_some(),
            _ => false,
        };
        if !keep {
            self.state.repo_filter = None;
        }
    }

    /// One line for the footer when a workspace opens with something to say:
    /// repositories whose own config is untrusted (their scripts and
    /// `copy_files` are off until `agtx trust` is run inside them), and
    /// declared repositories that were skipped.
    fn workspace_startup_warning(&self) -> Option<String> {
        let ws = self.state.workspace.as_ref()?;
        let store = crate::config::TrustStore::load().unwrap_or_default();
        let untrusted: Vec<&str> = ws
            .repos
            .iter()
            .filter(|r| {
                let cfg = ProjectConfig::load(&r.root).unwrap_or_default();
                !dangerous_fields(&cfg).is_empty() && !store.is_trusted(&r.root)
            })
            .map(|r| r.name.as_str())
            .collect();
        let mut parts = Vec::new();
        if !untrusted.is_empty() {
            parts.push(format!(
                "Untrusted repo config ({}): scripts and copy_files disabled — run `agtx trust` in each",
                untrusted.join(", ")
            ));
        }
        parts.extend(ws.warnings.iter().cloned());
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The board's root directory: the project, or the workspace.
    fn board_root(&self) -> PathBuf {
        self.state
            .project_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// A task's stored repository, honoured only on a workspace board — so a
    /// stray value on a single-repo project can never point git elsewhere.
    fn task_repo_rel<'a>(&self, task: &'a Task) -> Option<&'a str> {
        self.state
            .workspace
            .as_ref()
            .and(task.repo_path.as_deref())
    }

    /// The repository a task's git work runs in. See `crate::workspace`.
    fn task_repo_root(&self, task: &Task) -> PathBuf {
        crate::workspace::task_repo_root(&self.board_root(), self.task_repo_rel(task))
    }

    /// The settings of the repository a task runs in: the board's own for a
    /// single-repo task, else the board's overridden by the repository's
    /// `.agtx/config.toml` (subject to that repository's own trust).
    fn repo_settings(&self, task: &Task) -> crate::workspace::RepoSettings {
        crate::workspace::RepoSettings::load(
            &self.board_root(),
            self.task_repo_rel(task),
            &self.state.config,
            self.state.flags.no_init_scripts,
        )
    }

    /// The profile `task` launches under: its own, else its repository's
    /// `default_profile`, else the board's (see `RepoSettings::effective_profile`).
    fn task_profile(&self, task: &Task) -> Option<String> {
        self.repo_settings(task)
            .effective_profile(task.profile.as_deref())
    }

    /// The window environment for [`task_profile`](Self::task_profile).
    fn task_profile_env(&self, task: &Task) -> Vec<(String, String)> {
        profile_env_for(&self.state.config, &task.id, self.task_profile(task).as_deref())
    }

    /// The arguments every route into a fresh worktree shares — planning,
    /// research and Backlog → Running. Only the phase's own prompt and launch
    /// command differ, so those are the caller's.
    fn setup_params(
        &self,
        task: &Task,
        agent: &str,
        plugin: &Option<WorkflowPlugin>,
        project_path: &Path,
        prompt: String,
        skill_cmd: Option<String>,
    ) -> SetupParams {
        let config = &self.state.config;
        let no_init_scripts = self.state.flags.no_init_scripts;
        let repo = self.repo_settings(task);
        let profile = repo.effective_profile(task.profile.as_deref());
        // A workspace epic with no repository spans them all: it gets a plain
        // directory under the workspace instead of a worktree in any one.
        let mode = match &self.state.workspace {
            Some(_) if task.is_epic() && self.task_repo_rel(task).is_none() => {
                WorktreeMode::Scratch
            }
            _ if repo.skip_worktree => WorktreeMode::InPlace,
            _ => WorktreeMode::Git,
        };
        SetupParams {
            repo_root: repo.root,
            board_root: project_path.to_path_buf(),
            tmux_project_name: self.state.tmux_project_name.clone(),
            prompt,
            base_branch: task.base_branch.clone().unwrap_or(repo.base_branch),
            worktree_dir: repo.worktree_dir,
            branch_prefix: repo.branch_prefix,
            copy_files: repo.copy_files,
            // `RepoSettings` already dropped it under `no_init_scripts`.
            init_script: repo.init_script,
            skip_init_scripts: no_init_scripts,
            mode,
            epic_repos: match &self.state.workspace {
                Some(ws) if task.is_epic() => ws.repos.clone(),
                _ => Vec::new(),
            },
            workspace: self.state.workspace.is_some(),
            agent_hooks: config.agent_hooks,
            plugin: plugin.clone(),
            agent: agent.to_string(),
            all_phase_agents: collect_phase_agents(config, task),
            referenced_tasks: self.reference_infos(task),
            skill_cmd,
            profile_env: profile_env_for(config, &task.id, profile.as_deref()),
            profile,
            restart: false,
        }
    }

    /// What worktree setup copies into `.agtx/references/` for `task`: every
    /// task it references, plus its parent epic (for the epic's research).
    /// Fetched here because the DB is not `Send` and setup runs on a thread.
    fn reference_infos(&self, task: &Task) -> Vec<ReferencedTaskInfo> {
        let Some(db) = self.state.db.as_ref() else {
            return Vec::new();
        };
        let mut infos: Vec<ReferencedTaskInfo> = task
            .referenced_tasks
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .filter_map(|ref_id| db.get_task(ref_id).ok().flatten())
            .map(|ref_task| ReferencedTaskInfo {
                slug: generate_task_slug(&ref_task.id, &ref_task.title),
                branch_name: ref_task.branch_name.clone(),
                worktree_path: ref_task.worktree_path.clone(),
                repo_root: Some(self.task_repo_root(&ref_task)),
                parent_epic: false,
            })
            .collect();
        if let Some(epic) = task
            .parent_id
            .as_deref()
            .and_then(|id| db.get_task(id).ok().flatten())
        {
            infos.push(ReferencedTaskInfo {
                slug: generate_task_slug(&epic.id, &epic.title),
                branch_name: None,
                worktree_path: epic.worktree_path.clone(),
                repo_root: None,
                parent_epic: true,
            });
        }
        infos
    }

    /// Load the plugin that a specific task was created with.
    /// Falls back to bundled agtx plugin for tasks with no explicit plugin.
    fn load_task_plugin(&self, task: &Task) -> Option<WorkflowPlugin> {
        load_task_plugin(
            task,
            self.state.project_path.as_deref(),
            &self.state.config.default_agent,
        )
    }

    pub fn refresh_tasks(&mut self) -> Result<()> {
        // Before the reload, so an epic closed here shows as Done at once.
        if let Err(e) = self.complete_finished_epics() {
            tracing::warn!(error = %e, "Failed to close finished epics");
        }
        if let Some(db) = &self.state.db {
            let mut tasks = db.get_board_tasks()?;
            // From the whole board, before narrowing: a dependency in another
            // repository still holds a task up.
            self.state.dep_counts = crate::tui::dep_graph::dep_counts(&tasks);
            // Narrowing happens before `set_tasks`, so lanes, columns and the
            // cursor are derived from what is shown and need no filter of their
            // own.
            if let (Some(_), Some(rel)) = (&self.state.workspace, &self.state.repo_filter) {
                tasks = crate::workspace::filter_tasks_by_repo(tasks, rel);
            }
            self.state.board.set_tasks(tasks);
            // Refresh dependency satisfaction cache for backlog tasks with references
            self.state.deps_satisfied_cache.clear();
            for task in &self.state.board.tasks {
                if task.referenced_tasks.is_some() {
                    self.state
                        .deps_satisfied_cache
                        .insert(task.id.clone(), db.deps_satisfied(task));
                }
            }
        }
        Ok(())
    }

    /// Closes every epic whose children are all Done: the epic moves to Done,
    /// its session and worktree are cleaned up behind it (`.agtx/` archived, so
    /// the research survives), and its branch is deleted.
    ///
    /// No PR or uncommitted-changes prompt: an epic's branch carries no
    /// deliverable — the children shipped the work — and its research is
    /// archived before the worktree goes. Returns whether any epic closed.
    fn complete_finished_epics(&mut self) -> Result<bool> {
        let (Some(db), Some(project_path)) =
            (self.state.db.as_ref(), self.state.project_path.clone())
        else {
            return Ok(false);
        };
        let tasks = db.get_all_tasks()?;
        let mut closed = false;
        for epic in tasks
            .iter()
            .filter(|t| t.is_epic() && t.status != TaskStatus::Done)
        {
            let children: Vec<&Task> = tasks
                .iter()
                .filter(|t| t.parent_id.as_deref() == Some(epic.id.as_str()))
                .collect();
            if !crate::db::ready_to_close(&children) {
                continue;
            }
            // Persist Done first: the row no longer qualifies on the next pass,
            // so a re-entrant refresh cannot start a second cleanup.
            let mut done = epic.clone();
            done.status = TaskStatus::Done;
            done.session_name = None;
            done.worktree_path = None;
            done.escalation_note = None;
            done.updated_at = chrono::Utc::now();
            db.update_task(&done)?;
            closed = true;
            tracing::info!(task_id = %epic.id, "Epic closed: every child is Done");

            self.state.stuck_task_notified.remove(&epic.id);
            self.state.stuck_task_idle_since.remove(&epic.id);
            self.state.phase_status_cache.remove(&epic.id);
            self.state.pane_content_hashes.remove(&epic.id);

            let tmux_ops = Arc::clone(&self.state.tmux_ops);
            let git_ops = Arc::clone(&self.state.git_ops);
            let project_path = project_path.clone();
            let repo = self.repo_settings(epic);
            let cleanup_script = repo.cleanup_script;
            let repo_root = repo.root;
            let epic = epic.clone();
            std::thread::spawn(move || {
                cleanup_task_resources(
                    &epic.id,
                    &epic.agent,
                    &epic.branch_name,
                    &epic.session_name,
                    &epic.worktree_path,
                    cleanup_script.as_deref(),
                    &project_path,
                    &repo_root,
                    tmux_ops.as_ref(),
                    git_ops.as_ref(),
                );
                // The epic branch is research scaffolding, never merged or pushed.
                // A workspace epic's scratch directory never had one.
                let scratch = epic
                    .worktree_path
                    .as_deref()
                    .is_some_and(|wt| is_scratch_dir(&project_path, wt));
                if let (Some(branch), false) = (&epic.branch_name, scratch) {
                    let _ = git_ops.delete_branch(&repo_root, branch);
                }
            });
        }
        Ok(closed)
    }

    fn refresh_projects(&mut self) -> Result<()> {
        // Load projects from global database
        let db_projects = self.state.global_db.get_all_projects()?;

        // A project joined into a workspace is listed as the workspace's repo
        // row; its own row would open a board nothing reads any more. A join
        // whose workspace is gone keeps the row, so that board stays reachable.
        let global_db = &self.state.global_db;
        let mut indexed: Vec<_> = db_projects
            .into_iter()
            .filter(|p| {
                p.joined_into.is_none()
                    || crate::join::joined_redirect(global_db, Path::new(&p.path)).is_none()
            })
            .collect();
        // Sort alphabetically by name (case-insensitive)
        indexed.sort_by_key(|a| a.name.to_lowercase());

        // A workspace expands into a header row and one row per repository,
        // discovered now — they are not indexed themselves.
        let mut rows = Vec::new();
        for p in indexed {
            let workspace = crate::workspace::Workspace::load(Path::new(&p.path));
            rows.push(ProjectInfo {
                name: p.name,
                path: p.path.clone(),
                kind: if workspace.is_some() {
                    ProjectKind::Workspace
                } else {
                    ProjectKind::Project
                },
            });
            for repo in workspace.map(|w| w.repos).unwrap_or_default() {
                rows.push(ProjectInfo {
                    name: repo.name,
                    path: p.path.clone(),
                    kind: ProjectKind::Repo(repo.rel),
                });
            }
        }
        // `rebuild_sidebar_rows` leaves an empty `sidebar_all` alone (hand-built
        // test lists), so an index with no rows left clears the list here.
        if rows.is_empty() {
            self.state.projects.clear();
            self.state.selected_project = 0;
        }
        self.state.sidebar_all = rows;
        self.reload_workspace();

        // Select the board's own row — its workspace header when that repo
        // row is folded away.
        let current = self.state.project_path.as_ref().map(|project_path| {
            let path = project_path.to_string_lossy().into_owned();
            let kind = match &self.state.repo_filter {
                Some(rel) => ProjectKind::Repo(rel.clone()),
                None if self.state.workspace.is_some() => ProjectKind::Workspace,
                None => ProjectKind::Project,
            };
            (path, kind)
        });
        if self.state.sidebar_anchor.is_none() {
            self.state.sidebar_anchor = current.as_ref().map(|(path, _)| path.clone());
        }
        self.rebuild_sidebar_rows(current);

        Ok(())
    }

    /// Recompute the visible sidebar rows from `sidebar_all` and the folds,
    /// putting the cursor on `keep` (or its header, if `keep` is folded away).
    /// Without `keep`, or when it is not found, the cursor index only clamps.
    fn rebuild_sidebar_rows(&mut self, keep: Option<(String, ProjectKind)>) {
        if self.state.sidebar_all.is_empty() {
            return;
        }
        self.state.projects = visible_sidebar_rows(
            &self.state.sidebar_all,
            self.state.sidebar_anchor.as_deref(),
            &self.state.sidebar_folds,
        );
        if let Some(pos) = keep
            .as_ref()
            .and_then(|(path, kind)| sidebar_row_index(&self.state.projects, path, kind))
        {
            self.state.selected_project = pos;
        }
        if self.state.selected_project >= self.state.projects.len() {
            self.state.selected_project = self.state.projects.len().saturating_sub(1);
        }
    }

    /// Whether the workspace at `path` shows its repository rows now.
    fn workspace_is_expanded(&self, path: &str) -> bool {
        workspace_expanded(
            path,
            self.state.sidebar_anchor.as_deref(),
            &self.state.sidebar_folds,
        )
    }

    /// The selected sidebar row as a key that survives a rebuild.
    fn selected_sidebar_key(&self) -> Option<(String, ProjectKind)> {
        self.state
            .projects
            .get(self.state.selected_project)
            .map(|p| (p.path.clone(), p.kind.clone()))
    }

    /// Fold or unfold the workspace at `path` by the user's choice. Folding
    /// it while the cursor is on one of its repositories moves the cursor to
    /// the header and widens the board to the whole workspace, so cursor and
    /// board stay in agreement.
    fn set_workspace_fold(&mut self, path: &str, expanded: bool) -> Result<()> {
        if self.state.sidebar_all.is_empty() {
            return Ok(());
        }
        self.state.sidebar_folds.insert(path.to_string(), expanded);
        let keep = self.selected_sidebar_key();
        let left_repo = !expanded
            && matches!(&keep, Some((p, ProjectKind::Repo(_))) if p == path);
        let keep = if left_repo {
            Some((path.to_string(), ProjectKind::Workspace))
        } else {
            keep
        };
        self.rebuild_sidebar_rows(keep);
        if left_repo {
            if let Some(header) = self.state.projects.get(self.state.selected_project).cloned() {
                self.switch_to_project_keep_sidebar(&header)?;
            }
        }
        Ok(())
    }

    /// Make `path` the explicitly opened workspace: it expands and the
    /// previous anchor folds, except where the user chose otherwise.
    fn set_sidebar_anchor(&mut self, path: &str) {
        if self.state.sidebar_anchor.as_deref() == Some(path) {
            return;
        }
        self.state.sidebar_anchor = Some(path.to_string());
        let keep = self.selected_sidebar_key();
        self.rebuild_sidebar_rows(keep);
    }

    /// Push queued notifications to the orchestrator's tmux pane, but only when idle.
    /// Runs every 2s. Idle = pane content unchanged for ≥3s.
    fn deliver_orchestrator_notifications(&mut self) {
        // Only check every 2 seconds
        if self.state.orchestrator_last_check.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        self.state.orchestrator_last_check = Instant::now();

        let orch_target = match &self.state.orchestrator_session {
            Some(t) => t.clone(),
            None => return,
        };

        // Don't deliver until the agent is ready and has received the skill command
        if !self.state.orchestrator_ready.load(Ordering::Acquire) {
            return;
        }

        // Check window still exists
        if !is_orchestrator_live(self.state.tmux_ops.as_ref(), &orch_target) {
            self.state.orchestrator_session = None;
            self.state
                .orchestrator_ready
                .store(false, Ordering::Release);
            return;
        }

        // Capture current pane content (bottom portion for comparison)
        let current_content = self
            .state
            .tmux_ops
            .capture_pane(&orch_target)
            .unwrap_or_default();

        let result = check_orchestrator_idle(
            &current_content,
            &self.state.orchestrator_last_content,
            self.state.orchestrator_stable_since,
        );

        match result {
            OrchestratorIdleResult::Idle => {
                // Fall through to deliver notifications
            }
            OrchestratorIdleResult::Busy => {
                self.state.orchestrator_last_content = current_content;
                self.state.orchestrator_stable_since = Some(Instant::now());
                return;
            }
            OrchestratorIdleResult::Waiting => {
                if self.state.orchestrator_stable_since.is_none() {
                    self.state.orchestrator_stable_since = Some(Instant::now());
                }
                return;
            }
        }

        // Orchestrator is idle — deliver pending notifications
        let db = match &self.state.db {
            Some(db) => db,
            None => return,
        };

        let notifications = match db.consume_notifications() {
            Ok(n) if !n.is_empty() => n,
            _ => return,
        };

        let messages: Vec<String> = notifications.iter().map(|n| n.message.clone()).collect();
        let combined = format!("[agtx] {}", messages.join(" | "));
        let _ = self.state.tmux_ops.send_keys(&orch_target, &combined);

        // Reset idle tracking since we just sent input
        self.state.orchestrator_last_content.clear();
        self.state.orchestrator_stable_since = None;
    }

    /// Spawn a background thread to check phase statuses if no refresh is already running
    /// and the cache has expired for at least one task.
    fn maybe_spawn_session_refresh(&mut self) {
        // Don't spawn if a refresh is already in flight
        if self.state.session_refresh_rx.is_some() {
            return;
        }

        let now = Instant::now();
        const CACHE_TTL: std::time::Duration = PHASE_STATUS_CACHE_TTL;

        // Collect tasks that need checking (cache expired or never checked)
        let tasks_to_check: Vec<_> = self
            .state
            .board
            .tasks
            .iter()
            .filter(|t| has_live_phase_status(t))
            .filter(|t| {
                self.state
                    .phase_status_cache
                    .get(&t.id)
                    .is_none_or(|(_, ts)| now.duration_since(*ts) >= CACHE_TTL)
            })
            .map(|t| {
                // was_ready: true if previously Ready OR not in cache yet (first poll after startup).
                // This avoids false "newly ready" notifications for tasks that were already done before restart.
                let was_ready = self
                    .state
                    .phase_status_cache
                    .get(&t.id)
                    .is_none_or(|(prev, _)| *prev == PhaseStatus::Ready);
                (
                    t.id.clone(),
                    t.status,
                    t.worktree_path.clone(),
                    t.plugin.clone(),
                    t.session_name.clone(),
                    t.cycle,
                    was_ready,
                    t.agent.clone(),
                    t.phase_entered_at,
                    // `copy_back` lands in the task's repository, where
                    // `copy_files` reads it back from.
                    self.task_repo_root(t),
                )
            })
            .collect();

        if tasks_to_check.is_empty() {
            return;
        }

        let project_path = self.state.project_path.clone();
        let tmux_ops = Arc::clone(&self.state.tmux_ops);
        let input_sink = Arc::clone(&self.state.input_sink);
        let auto_trust = self.state.config.auto_trust;

        let (tx, rx) = mpsc::channel();
        self.state.session_refresh_rx = Some(rx);

        std::thread::spawn(move || {
            // Every window on the server, once, rather than a `list-windows`
            // process per task. `window_exists` is a membership test, and asking
            // tmux N times for the same answer was the largest remaining
            // per-task subprocess cost on the board.
            let live_windows = live_window_targets(tmux_ops.as_ref());

            let mut plugin_cache: HashMap<Option<String>, Option<WorkflowPlugin>> = HashMap::new();
            let mut statuses = Vec::new();
            let now_secs = chrono::Utc::now().timestamp();

            for (
                task_id,
                status,
                worktree_path,
                task_plugin,
                session_name,
                cycle,
                was_ready,
                agent,
                phase_entered_at,
                repo_root,
            ) in tasks_to_check
            {
                let plugin =
                    plugin_cache
                        .entry(task_plugin.clone())
                        .or_insert_with(|| match &task_plugin {
                            Some(name) => WorkflowPlugin::load(name, project_path.as_deref())
                                .ok()
                                .or_else(|| skills::load_bundled_plugin(name)),
                            None => skills::load_bundled_plugin("agtx"),
                        });

                let phase_status = if status == TaskStatus::Backlog {
                    // Preresearch copy-back
                    if let (Some(ref wt), Some(pp)) = (&worktree_path, &Some(&repo_root)) {
                        if let Some(ref p) = plugin {
                            if let Some(entries) = p.copy_back.get("preresearch") {
                                let all_at_root = !entries.is_empty()
                                    && entries.iter().all(|e| pp.join(e).exists());
                                if !all_at_root && !p.artifacts.preresearch.is_empty() {
                                    let any_artifact = p.artifacts.preresearch.iter().all(|a| {
                                        let path = Path::new(wt).join(a);
                                        if a.contains('*') {
                                            glob_path_exists(&path.to_string_lossy())
                                        } else {
                                            path.exists()
                                        }
                                    });
                                    if any_artifact {
                                        copy_back_to_project(Path::new(wt), pp, entries);
                                    }
                                }
                            }
                        }
                    }

                    let found = worktree_path
                        .as_ref()
                        .is_some_and(|wt| {
                            research_artifact_fresh(wt, &task_id, plugin, phase_entered_at)
                        });
                    if found {
                        PhaseStatus::Ready
                    } else {
                        PhaseStatus::Working
                    }
                } else if let Some(ref wt) = worktree_path {
                    if phase_artifact_fresh(wt, status, plugin, cycle, phase_entered_at) {
                        PhaseStatus::Ready
                    } else {
                        PhaseStatus::Working
                    }
                } else {
                    PhaseStatus::Working
                };

                // An artifact is written mid-turn; `Ready` waits for the turn to end
                // (`gate_ready_on_turn`). Decided here, before the copy-back below
                // acts on `Ready`, and the record is read once and reused for the
                // `Working` path further down.
                let window_alive = !window_is_gone(session_name.as_deref(), live_windows.as_ref());
                let hook_record = if window_alive
                    && matches!(phase_status, PhaseStatus::Working | PhaseStatus::Ready)
                {
                    worktree_path
                        .as_ref()
                        .and_then(|wt| hook_status::read_status(Path::new(wt), &task_id, now_secs))
                } else {
                    None
                };
                let phase_status =
                    gate_ready_on_turn(phase_status, hook_record.as_ref().map(|h| h.state));

                // Copy-back on Working → Ready transition
                if phase_status == PhaseStatus::Ready && !was_ready {
                    if let (Some(ref wt), Some(pp)) = (&worktree_path, &Some(&repo_root)) {
                        let phase_name = if status == TaskStatus::Backlog {
                            "research"
                        } else {
                            status.as_str()
                        };
                        if let Some(ref p) = plugin {
                            if let Some(entries) = p.copy_back.get(phase_name) {
                                copy_back_to_project(Path::new(wt), pp, entries);
                            }
                        }
                    }
                }

                // Check if tmux window still exists — if not, mark as Exited
                // (unless phase artifact was found, in which case it completed before the crash)
                //
                // Answered from one listing taken for the whole pass, rather
                // than a `list-windows` process per task on a 2-second timer.
                let window_gone = window_is_gone(session_name.as_deref(), live_windows.as_ref());
                let phase_status = if window_gone && phase_status == PhaseStatus::Working {
                    PhaseStatus::Exited
                } else {
                    phase_status
                };

                // The agent's own report of what it is doing, when it writes one.
                // Authoritative over the pane heuristic below.
                let hook_status = if phase_status == PhaseStatus::Working && !window_gone {
                    hook_record
                } else {
                    None
                };

                // Interactive prompts that block an agent are answered here as well
                // as during startup, because `wait_for_agent_ready` gives up after
                // ~60s and a slow agent can render its first-launch dialog later
                // than that — observed in an emulated swebench container, where
                // Claude showed the bypass warning well after the readiness window
                // had closed and nothing was left watching for it.
                // Only a *fresh `Working`* report proves the pane is dialog-free: the
                // agent is mid-turn, so it is past whatever gated its startup.
                // Only a *fresh* `Working` skips it. `read_status` ages out a
                // stale `Working`, but a `waiting`/`ended` record never expires
                // (`hook_status.rs:102`), so letting one suppress the capture
                // would hide a dialog rendered after a relaunch — which is
                // exactly the resume path.
                let hook_says_working = matches!(
                    hook_status.as_ref().map(|h| h.state),
                    Some(hook_status::HookState::Working)
                );
                let mut awaiting_trust: Option<String> = None;
                // One capture for this pass, shared by the dialog scan below and
                // the content hash further down. They ask different questions of
                // the same bytes, and reading the pane twice was a second `tmux`
                // process per task for every agent that reports no hook status —
                // which is the case the hash exists for in the first place.
                // `hook_says_working` implies a hook status exists, so this one
                // condition is exactly the union of the two below.
                let pane_text: Option<String> =
                    if phase_status == PhaseStatus::Working && !window_gone && !hook_says_working {
                        session_name.as_ref().and_then(|sn| {
                            capture_pane_text(sn, input_sink.as_ref(), tmux_ops.as_ref())
                        })
                    } else {
                        None
                    };
                if phase_status == PhaseStatus::Working && !window_gone && !hook_says_working {
                    if let Some(sn) = session_name.as_ref() {
                        if let Some(content) = pane_text.as_deref() {
                            // Detected whether or not it is answered: with
                            // `auto_trust` off this is what turns the card
                            // `Blocked`, so the user knows a decision is theirs to
                            // make rather than watching a task sit at "working".
                            if !auto_trust {
                                awaiting_trust = visible_security_dialog(Some(&agent), content)
                                    .map(str::to_string);
                            }
                            // A fresh state each poll: the attempt cap guards a
                            // single startup burst, whereas here the 2s cadence
                            // between polls is itself the pacing.
                            let mut st = LaunchDialogState::default();
                            dismiss_launch_dialog(
                                &tmux_ops,
                                sn,
                                Some(&agent),
                                content,
                                &mut st,
                                auto_trust,
                            );

                            // Mid-session approval prompts (Codex's "allow this
                            // MCP server to run tool") — a workaround for an
                            // interactive prompt, not part of status detection.
                            // Matched against this agent's own dialogs only: the
                            // refresh loop knows what runs in the pane, unlike
                            // `wait_for_agent_ready`.
                            answer_session_dialogs(&tmux_ops, sn, &agent, content);
                        }
                    }
                }

                // Pane hash is the fallback for agents that report nothing.
                // Skipping it when a hook status exists also drops one
                // `capture-pane` subprocess per task per refresh.
                let content_hash = if phase_status == PhaseStatus::Working
                    && !window_gone
                    && hook_status.is_none()
                {
                    pane_text.as_ref().map(|content| {
                        use std::hash::{Hash, Hasher};
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        content.hash(&mut hasher);
                        hasher.finish()
                    })
                } else {
                    None
                };

                statuses.push(SessionTaskStatus {
                    task_id,
                    phase_status,
                    content_hash,
                    hook_status,
                    awaiting_trust,
                    status,
                    worktree_path,
                    session_name,
                    agent,
                    was_ready,
                });
            }

            let _ = tx.send(SessionRefreshResult { statuses });
        });
    }

    /// Whether `task_runtime` is worth writing right now.
    ///
    /// The table exists so a *reader outside this process* can see phase status
    /// it cannot recompute. With no such reader the write is pure cost — and it
    /// is not a small one in aggregate: a transaction every couple of seconds,
    /// for the life of every agtx session, forever, on the chance a phone might
    /// one day connect.
    ///
    /// So publishing starts when someone actually asks for a board and stops
    /// when they stop. Two kinds of reader mark `board_watch`: the web server,
    /// on a board request — the `W` overlay's own child counts too, since
    /// starting it is an explicit request for mobile — and the MCP server, on
    /// `list_tasks` / `get_task`.
    ///
    /// The MCP reader is why this is not gated on the `serve` feature. A
    /// default build has no web server, but it always has `agtx mcp-serve`, and
    /// an orchestrator or oneshot session polling phase status is exactly the
    /// out-of-process reader this table is for. Compiling the call out would
    /// leave every such client reading a table nothing ever writes.
    ///
    /// The window is generous because the board no longer polls: someone can
    /// read it for minutes without issuing a request, and going quiet mid-read
    /// would freeze their phase icons rather than save anything worth having.
    fn should_publish_runtime(&self) -> bool {
        const WATCH_WINDOW: i64 = 10 * 60;

        #[cfg(feature = "serve")]
        if self.state.serve_session.is_some() {
            return true;
        }
        let Some(path) = &self.state.project_path else {
            return false;
        };
        self.state
            .global_db
            .board_watched_recently(
                &path.to_string_lossy(),
                chrono::Duration::seconds(WATCH_WINDOW),
            )
            .unwrap_or(false)
    }

    /// Apply results from the background session refresh thread.
    fn apply_session_refresh(&mut self, result: SessionRefreshResult) {
        let now = Instant::now();
        let mut runtime_rows: Vec<crate::db::TaskRuntime> = Vec::new();

        for task_status in result.statuses {
            // The refresh ran on a thread, so the task may have moved on since
            // it was selected. A Done task has no window, no worktree and no
            // agent, so every PhaseStatus is meaningless for it — and nothing
            // refreshes Done, so a value written here would sit on the card
            // forever. That is how a task moved to Done kept reading "Working".
            //
            // Only a task that is *on the board and no longer live* is dropped.
            // Absent means deleted or not yet reloaded, which are not the same
            // thing, and treating them as stale would discard good results
            // whenever this lands between a DB write and `refresh_tasks`.
            if self
                .state
                .board
                .tasks
                .iter()
                .any(|t| t.id == task_status.task_id && !has_live_phase_status(t))
            {
                self.state.phase_status_cache.remove(&task_status.task_id);
                continue;
            }

            // The pass snapshotted tasks before it ran, so a transition that
            // landed meanwhile leaves this verdict describing the *previous*
            // phase — Running's `execute.md` would read as `review:ready`.
            // Dropped rather than applied; the next pass, two seconds on,
            // computes it against the right phase.
            if self
                .state
                .board
                .tasks
                .iter()
                .any(|t| t.id == task_status.task_id && t.status != task_status.status)
            {
                continue;
            }

            let mut phase = task_status.phase_status;

            // A trust prompt outranks every liveness signal below it. The agent is
            // alive and idle by any pane or hook measure, but it is waiting on a
            // person — showing that as `Working` or `Idle` is what left users
            // watching a task that would never move.
            if let Some(ref dialog) = task_status.awaiting_trust {
                if phase == PhaseStatus::Working || phase == PhaseStatus::Idle {
                    phase = PhaseStatus::Blocked;
                    self.state.pane_content_hashes.remove(&task_status.task_id);
                    self.state.trust_blocked.insert(task_status.task_id.clone());
                    self.state.blocked_reasons.insert(
                        task_status.task_id.clone(),
                        trust_blocked_reason(&task_status.agent, dialog),
                    );
                }
            } else {
                self.state.trust_blocked.remove(&task_status.task_id);
            }

            if phase == PhaseStatus::Working {
                match task_status.hook_status.as_ref().map(|h| h.state) {
                    // The agent told us what it is doing — believe it, and drop
                    // the pane history so a later fallback starts clean.
                    Some(HookState::Working) => {
                        self.state.pane_content_hashes.remove(&task_status.task_id);
                    }
                    Some(HookState::Blocked) => {
                        phase = PhaseStatus::Blocked;
                        self.state.pane_content_hashes.remove(&task_status.task_id);
                    }
                    // Turn ended with no artifact yet: what Idle has always meant.
                    Some(HookState::Waiting) => {
                        phase = PhaseStatus::Idle;
                        self.state.pane_content_hashes.remove(&task_status.task_id);
                    }
                    Some(HookState::Ended) => {
                        phase = PhaseStatus::Exited;
                        self.state.pane_content_hashes.remove(&task_status.task_id);
                    }
                    // No hook report: unchanged 15s pane-hash heuristic.
                    None => {
                        if let Some(hash) = task_status.content_hash {
                            let entry = self
                                .state
                                .pane_content_hashes
                                .entry(task_status.task_id.clone())
                                .or_insert((hash, now));
                            if entry.0 != hash {
                                *entry = (hash, now);
                            } else if now.duration_since(entry.1)
                                >= std::time::Duration::from_secs(15)
                            {
                                phase = PhaseStatus::Idle;
                            }
                        }
                    }
                }
            } else if matches!(phase, PhaseStatus::Ready | PhaseStatus::Exited) {
                self.state.pane_content_hashes.remove(&task_status.task_id);
            }

            // Keep the reason text alongside the status so the card and the
            // orchestrator notification can name what the agent is waiting for.
            match (phase, task_status.hook_status.as_ref()) {
                // A trust block already wrote its own reason, and no agent hook
                // knows about it — the agent has not started reporting yet.
                _ if task_status.awaiting_trust.is_some() => {}
                (PhaseStatus::Blocked, Some(h)) => {
                    if let Some(msg) = h.message.clone() {
                        self.state
                            .blocked_reasons
                            .insert(task_status.task_id.clone(), msg);
                    }
                }
                _ => {
                    self.state.blocked_reasons.remove(&task_status.task_id);
                }
            }

            let newly_ready = phase == PhaseStatus::Ready && !task_status.was_ready;
            self.state
                .phase_status_cache
                .insert(task_status.task_id.clone(), (phase, now));

            // Collect the resolved status for readers in other processes, to be
            // published as one transaction below. This is the only writer:
            // `phase` is final here, after every override above, and recomputing
            // it elsewhere would mean duplicating the artifact-check and
            // pane-hash pipeline against the same panes.
            let pane = self.state.pane_content_hashes.get(&task_status.task_id);
            runtime_rows.push(crate::db::TaskRuntime {
                task_id: task_status.task_id.clone(),
                phase_status: phase,
                status: Some(task_status.status),
                pane_hash: pane.map(|(h, _)| h.to_string()),
                // `Instant` has no epoch, so the stored wall-clock time is
                // derived from how long ago the change was.
                pane_changed_at: pane.map(|(_, at)| {
                    chrono::Utc::now()
                        - chrono::Duration::from_std(now.duration_since(*at))
                            .unwrap_or_else(|_| chrono::Duration::zero())
                }),
                updated_at: chrono::Utc::now(),
            });

            // Notify orchestrator when a phase completes (newly Ready). Not for
            // an epic: the orchestrator cannot act on one, and the user drives
            // its research and split.
            let is_epic = self
                .state
                .board
                .tasks
                .iter()
                .any(|t| t.id == task_status.task_id && t.is_epic());
            if newly_ready && !is_epic && self.state.orchestrator_session.is_some() {
                if let Some(db) = &self.state.db {
                    let task_title = self
                        .state
                        .board
                        .tasks
                        .iter()
                        .find(|t| t.id == task_status.task_id)
                        .map(|t| t.title.as_str())
                        .unwrap_or("unknown");
                    let phase_name = if task_status.status == TaskStatus::Backlog {
                        "research"
                    } else {
                        task_status.status.as_str()
                    };
                    let short_id = if task_status.task_id.len() >= 8 {
                        &task_status.task_id[..8]
                    } else {
                        &task_status.task_id
                    };
                    let notif = crate::db::Notification::for_task(
                        crate::db::NotificationKind::PhaseCompleted,
                        &task_status.task_id,
                        format!(
                            "Task \"{}\" ({}) completed phase: {}",
                            task_title, short_id, phase_name
                        ),
                    );
                    let _ = db.create_notification(&notif);
                }
            }

            // Auto merge-conflict check for Review tasks
            if task_status.status == TaskStatus::Review
                && !self
                    .state
                    .merge_conflict_checked
                    .contains(&task_status.task_id)
            {
                let should_check = match phase {
                    PhaseStatus::Ready => newly_ready,
                    PhaseStatus::Idle => self
                        .state
                        .pane_content_hashes
                        .get(&task_status.task_id)
                        .is_some_and(|(_, last_change)| {
                            now.duration_since(*last_change) >= std::time::Duration::from_secs(30)
                        }),
                    _ => false,
                };

                if should_check {
                    if let (Some(ref wt), Some(ref sn)) =
                        (&task_status.worktree_path, &task_status.session_name)
                    {
                        if self.state.tmux_ops.window_exists(sn).unwrap_or(false) {
                            self.state
                                .merge_conflict_checked
                                .insert(task_status.task_id.clone());

                            let git_ops = Arc::clone(&self.state.git_ops);
                            let tmux_ops = Arc::clone(&self.state.tmux_ops);
                            let wt = wt.clone();
                            let sn = sn.clone();
                            let agent_name = task_status.agent.clone();

                            std::thread::spawn(move || {
                                if let Ok(true) = git_ops.fetch_and_check_conflicts(Path::new(&wt))
                                {
                                    // The skill merges inside the worktree; a
                                    // hidden agtx file would make it abort.
                                    task_resources::restore_hidden_agtx_files(Path::new(&wt));
                                    let skill_cmd = skills::transform_plugin_command(
                                        "/agtx:merge-conflicts",
                                        &agent_name,
                                    );
                                    send_skill_and_prompt(
                                        &tmux_ops,
                                        &sn,
                                        &skill_cmd,
                                        "The feature branch has merge conflicts with the default branch. Please resolve them now.",
                                        &None,
                                        "",
                                        &agent_name,
                                        &[],
                                        false,
                                    );
                                }
                            });
                        }
                    }
                }
            }

            // Stuck-task notification: fire once when Planning/Running task has been Idle for 1+ min
            // Void plugin tasks are fully user-managed — no stuck notifications
            let task_plugin = self
                .state
                .board
                .tasks
                .iter()
                .find(|t| t.id == task_status.task_id)
                .and_then(|t| t.plugin.as_deref());
            // A task parked on a trust prompt is deliberately excluded. The
            // orchestrator's remedies are `send_to_task` (a nudge) and
            // `escalate_to_user`, and the nudge would be typed **into the dialog** —
            // the exact corruption `LAUNCH_DIALOGS` scoping exists to prevent. It is
            // also not a task the orchestrator can unstick: only the user can answer.
            // The `Blocked` badge and its reason already say so on the board.
            let trust_blocked = self.state.trust_blocked.contains(&task_status.task_id);
            if matches!(
                task_status.status,
                TaskStatus::Planning | TaskStatus::Running
            ) && matches!(phase, PhaseStatus::Idle | PhaseStatus::Blocked)
                && !trust_blocked
                && self.state.orchestrator_session.is_some()
                && should_send_stuck_notification(task_plugin)
            {
                let stuck_key = format!("{}:{}", task_status.task_id, task_status.status.as_str());
                if !self.state.stuck_task_notified.contains(&stuck_key) {
                    // Blocked is agent-reported: the agent has *said* it is
                    // waiting on a human, so there is nothing to wait out. Idle is
                    // still a guess from pane output, so it keeps its 1m settle.
                    let blocked = phase == PhaseStatus::Blocked;
                    let idle_since = self
                        .state
                        .stuck_task_idle_since
                        .entry(task_status.task_id.clone())
                        .or_insert(now);

                    if blocked
                        || now.duration_since(*idle_since) >= std::time::Duration::from_secs(60)
                    {
                        self.state.stuck_task_notified.insert(stuck_key);

                        if let Some(db) = &self.state.db {
                            let task_title = self
                                .state
                                .board
                                .tasks
                                .iter()
                                .find(|t| t.id == task_status.task_id)
                                .map(|t| t.title.as_str())
                                .unwrap_or("unknown");
                            let short_id = if task_status.task_id.len() >= 8 {
                                &task_status.task_id[..8]
                            } else {
                                &task_status.task_id
                            };
                            let reason = self.state.blocked_reasons.get(&task_status.task_id);
                            let message = match (blocked, reason) {
                                (true, Some(r)) => format!(
                                    "Task \"{}\" ({}) is blocked in phase {} waiting for: {}",
                                    task_title,
                                    short_id,
                                    task_status.status.as_str(),
                                    r
                                ),
                                (true, None) => format!(
                                    "Task \"{}\" ({}) is blocked in phase {} waiting for user input",
                                    task_title,
                                    short_id,
                                    task_status.status.as_str()
                                ),
                                _ => format!(
                                    "Task \"{}\" ({}) has been idle for 1m in phase: {}",
                                    task_title,
                                    short_id,
                                    task_status.status.as_str()
                                ),
                            };
                            let notif = crate::db::Notification::for_task(
                                crate::db::NotificationKind::TaskStuck,
                                &task_status.task_id,
                                message,
                            );
                            let _ = db.create_notification(&notif);
                        }
                    }
                }
            } else if !matches!(phase, PhaseStatus::Idle | PhaseStatus::Blocked) {
                // Task is working again — reset the idle-since timer
                self.state
                    .stuck_task_idle_since
                    .remove(&task_status.task_id);
            }
        }

        // One commit for the whole pass, and only when something is reading.
        // Pruning rides along inside it — see `publish_task_runtime`; it is done
        // there rather than at the delete sites because MCP deletes tasks from
        // another process entirely.
        if self.should_publish_runtime() {
            if let Some(db) = &self.state.db {
                if let Err(e) = db.publish_task_runtime(&runtime_rows) {
                    tracing::warn!(error = %e, "failed to publish task runtime");
                }
            }
        }
    }

    /// Re-deploy agent configs for this board's worktrees whose marker names
    /// another binary or another board (see `refresh_stale_worktree_configs`).
    fn redeploy_stale_worktree_configs(&self) {
        let Some(ref project_path) = self.state.project_path else {
            return;
        };
        let candidates: Vec<(String, Option<String>, Vec<String>)> = self
            .state
            .board
            .tasks
            .iter()
            .filter(|t| t.status != TaskStatus::Done)
            .filter_map(|t| {
                t.worktree_path.clone().map(|wt| {
                    (
                        wt,
                        t.plugin.clone(),
                        collect_phase_agents(&self.state.config, t),
                    )
                })
            })
            .collect();
        if !candidates.is_empty() {
            refresh_stale_worktree_configs(
                candidates,
                project_path.clone(),
                self.state.config.agent_hooks,
            );
        }
    }

    fn switch_to_project(&mut self, project: &ProjectInfo) -> Result<()> {
        self.switch_to_project_keep_sidebar(project)?;
        if let Some(path) = self.state.project_path.as_ref() {
            let path = path.to_string_lossy().into_owned();
            self.set_sidebar_anchor(&path);
        }
        // Unfocus sidebar
        self.state.sidebar_focused = false;
        Ok(())
    }

    fn switch_to_project_keep_sidebar(&mut self, project: &ProjectInfo) -> Result<()> {
        let project_path = PathBuf::from(&project.path);

        // Moving between a workspace and its repositories only narrows the
        // board: same database, same session, nothing to reload.
        if project.kind != ProjectKind::Project
            && self.state.workspace.is_some()
            && self.state.project_path.as_deref() == Some(project_path.as_path())
        {
            self.state.repo_filter = project.repo_filter();
            return self.refresh_tasks();
        }

        // Check if project path exists
        if !project_path.exists() {
            // Skip non-existent projects silently
            return Ok(());
        }

        // A repository joined into a workspace opens as the workspace, narrowed
        // to it. `refresh_projects` hides such rows; this covers any other way in.
        if project.kind == ProjectKind::Project {
            if let Some((workspace, rel)) =
                crate::join::joined_redirect(&self.state.global_db, &project_path)
            {
                let redirected = ProjectInfo {
                    name: crate::join::board_name(&workspace),
                    path: workspace.to_string_lossy().to_string(),
                    kind: ProjectKind::Repo(rel),
                };
                return self.switch_to_project_keep_sidebar(&redirected);
            }
        }

        // Update current project
        self.state.project_name = project.name.clone();
        self.state.tmux_project_name = tmux::safe_session_name(&project.name);
        self.state.project_path = Some(project_path.clone());

        // Open project database (create if needed)
        match Database::open_project(&project_path) {
            Ok(db) => self.state.db = Some(db),
            Err(_) => {
                // If we can't open the db, skip this project
                return Ok(());
            }
        }

        // Update last_opened in global db
        let proj = crate::db::Project::new(&project.name, &project.path);
        let _ = self.state.global_db.upsert_project(&proj);

        // Ensure tmux session exists
        ensure_project_tmux_session(
            &self.state.tmux_project_name,
            &project_path,
            self.state.tmux_ops.as_ref(),
        );
        // The control client attaches to a session, and the old project's may be
        // killed later. Delivery does not depend on which one it is — commands
        // carry their own target — but the next *connect* does.
        self.state
            .input_sink
            .set_session(&self.state.tmux_project_name);

        // Clear per-task caches from previous project
        self.state.merge_conflict_checked.clear();
        self.state.stuck_task_notified.clear();
        self.state.stuck_task_idle_since.clear();

        // Reload config for the new project so per-phase agent overrides are respected
        let global_config = GlobalConfig::load().unwrap_or_default();
        let project_config = ProjectConfig::load(&project_path).unwrap_or_default();
        self.state.config = MergedConfig::merge(&global_config, &project_config);
        self.state.cached_plugin = Some(load_plugin_if_configured(
            &self.state.config,
            Some(&project_path),
        ));
        self.state.repo_filter = project.repo_filter();
        self.reload_workspace();

        // Reload tasks for new project
        self.refresh_tasks()?;
        self.state.board.focus_first_lane();

        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Stop a server started from the overlay. tmux windows deliberately
        // outlive agtx; a child server must not, or it holds its port with
        // nothing on screen owning it. Quitting is the only thing that stops
        // it — closing the overlay does not.
        self.state.serve_session = None;

        // Deliver what is still queued and stop the broker before the process
        // goes away — the last characters typed into a pane were typed on
        // purpose. Bounded by the queue depth, so quitting stays instant.
        self.state.input_sink.shutdown();
        match self.terminal.backend_mut() {
            AppBackend::Crossterm(backend) => {
                let _ = disable_raw_mode();
                let _ = execute!(backend, LeaveAlternateScreen, DisableBracketedPaste);
            }
            #[cfg(feature = "test-mocks")]
            AppBackend::Test(_) => {}
        }
    }
}

// =============================================================================
// Orchestrator idle detection (extracted for testability)
// =============================================================================

/// Result of checking whether the orchestrator is idle and ready for notifications.
#[derive(Debug, PartialEq)]
enum OrchestratorIdleResult {
    /// Agent is idle — safe to deliver notifications.
    Idle,
    /// Content changed and no idle signal — agent is actively working.
    Busy,
    /// Content unchanged but not stable long enough — keep waiting.
    Waiting,
}

/// Idle detection duration for the stability fallback (no `[agtx:idle]` signal).
const ORCHESTRATOR_IDLE_FALLBACK_SECS: u64 = 15;

/// Pure idle-detection logic for the orchestrator pane.
///
/// Checks two conditions (first match wins):
/// 1. **Explicit signal**: pane content contains `[agtx:idle]` → `Idle`
/// 2. **Stability fallback**: pane unchanged for ≥15s → `Idle`
///
/// Returns `Busy` when content changed without the idle signal,
/// `Waiting` when content is unchanged but the timer hasn't elapsed.
fn check_orchestrator_idle(
    current_content: &str,
    last_content: &str,
    stable_since: Option<Instant>,
) -> OrchestratorIdleResult {
    let has_idle_signal = current_content.contains("[agtx:idle]");
    let content_changed = current_content != last_content;

    if content_changed {
        if has_idle_signal {
            OrchestratorIdleResult::Idle
        } else {
            OrchestratorIdleResult::Busy
        }
    } else {
        // Content unchanged — check stability timer
        match stable_since {
            Some(t)
                if t.elapsed()
                    >= std::time::Duration::from_secs(ORCHESTRATOR_IDLE_FALLBACK_SECS) =>
            {
                OrchestratorIdleResult::Idle
            }
            _ => OrchestratorIdleResult::Waiting,
        }
    }
}

/// Returns true if the task already has a tmux window that is currently alive.
/// Used to decide whether to reuse an existing session instead of creating a new one.
fn task_has_live_session(task: &Task, tmux_ops: &dyn TmuxOperations) -> bool {
    task.session_name
        .as_ref()
        .is_some_and(|s| tmux_ops.window_exists(s).unwrap_or(false))
}

fn ensure_project_tmux_session(
    project_name: &str,
    project_path: &Path,
    tmux_ops: &dyn TmuxOperations,
) {
    if !tmux_ops.has_session(project_name) {
        let _ = tmux_ops.create_session(project_name, &project_path.to_string_lossy());
    }
}

/// Recover a task's tmux session by creating a new window with the agent's resume command.
/// Used when the tmux window has been lost (server restart, manual kill, etc.)
/// but the task's worktree and agent session data still exist on disk.
/// Returns the tmux target string on success.
fn recover_task_session(
    task: &Task,
    project_name: &str,
    project_path: &Path,
    tmux_ops: &dyn TmuxOperations,
    agent_ops: &dyn AgentOperations,
    profile_env: &[(String, String)],
) -> Result<String> {
    let worktree_path = task
        .worktree_path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Task has no worktree path"))?;

    if !Path::new(worktree_path).exists() {
        anyhow::bail!("Worktree no longer exists: {}", worktree_path);
    }

    let target = task
        .session_name
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Task has no session name"))?;
    let (session, window) = target
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("Invalid session name format: {}", target))?;

    ensure_project_tmux_session(project_name, project_path, tmux_ops);

    let resume_cmd = agent_ops.build_resume_command();

    tmux_ops.create_window(
        session,
        window,
        worktree_path,
        Some(resume_cmd),
        true,
        &agtx_task_env(&task.id, worktree_path, profile_env),
    )?;

    Ok(target.clone())
}

/// Whether a task can have a meaningful phase status right now.
///
/// Both halves of the refresh contract read this: `maybe_spawn_session_refresh`
/// to decide what to poll, and `apply_session_refresh` to decide what to keep.
/// They must agree — the refresh runs on a thread, so a task can leave a
/// refreshable status between being selected and its result coming back, and
/// nothing polls Done to correct a value written after the fact.
fn has_live_phase_status(task: &Task) -> bool {
    let refreshable = matches!(
        task.status,
        TaskStatus::Planning | TaskStatus::Running | TaskStatus::Review
    ) || (task.status == TaskStatus::Backlog && task.session_name.is_some());
    refreshable && (task.worktree_path.is_some() || task.session_name.is_some())
}

/// Record where review got to, so the next one can read only what came after.
///
/// Written when a task leaves Review for Running — the resume path — because
/// that commit is exactly "what the last review already looked at". The next
/// review reads the file and diffs from there instead of re-reading the whole
/// branch, which it would otherwise do every cycle: `clear_context_on_advance`
/// means the review agent starts with no memory of its own previous pass.
///
/// A file in the worktree rather than a column on the task, because the only
/// reader is the review skill and it is already reading `.agtx/`. Nothing
/// queries this, so a schema change would buy nothing, and it is removed with
/// the worktree it describes.
///
/// **This is a commit, so it describes committed work only** — a phase that
/// leaves changes uncommitted is not represented here. That is why the skill
/// pairs `<marker>..HEAD` with `git status --short`: between them they cover
/// what was committed since the marker *and* whatever is still uncommitted now.
/// The two can overlap — work that was uncommitted when the marker was written
/// and committed afterwards falls into both — so such a change is reviewed
/// twice. Erring that way is deliberate: the failure mode is a redundant read,
/// never a skipped one.
///
/// The second half is `git status --short` and not `git diff HEAD` because
/// **`git diff` does not show untracked files at all**. A brand-new file from
/// the running phase is absent from the range diff (not committed) and absent
/// from the working-tree diff (not tracked), so the obvious pairing reviews it
/// in neither. `the_marker_never_covers_uncommitted_work` pins that.
///
/// Best-effort: a task with no worktree, or a repository that cannot be read,
/// simply leaves no marker and the next review falls back to the full diff —
/// which is the correct answer when the reviewed point is unknown.
fn mark_reviewed_point(task: &Task) {
    let Some(worktree) = task.worktree_path.as_deref() else {
        return;
    };
    let worktree = Path::new(worktree);
    let Ok(sha) = crate::git::head_sha(worktree) else {
        return;
    };
    let dir = worktree.join(".agtx");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Err(e) = std::fs::write(dir.join(REVIEWED_AT_FILE), format!("{sha}\n")) {
        tracing::warn!(task_id = %task.id, error = %e, "Failed to record the reviewed point");
    }
}

/// Helper function to create a centered rect
/// Clamp a horizontal scroll offset (in level-columns) so the selected level is
/// visible within a viewport `visible` columns wide. Returns the new offset.
///
/// - If the selection is left of the window, scroll left to it.
/// - If it is at/past the right edge, scroll right so it sits on the last
///   visible column.
/// - The offset never exceeds what keeps the last column flush with the right
///   edge (no blank trailing space when the graph is wider than the viewport).
fn clamp_scroll_to_selected(
    scroll: usize,
    sel_level: usize,
    visible: usize,
    level_count: usize,
) -> usize {
    let visible = visible.max(1);
    let mut start = scroll.min(level_count.saturating_sub(1));
    if sel_level < start {
        start = sel_level;
    } else if sel_level >= start + visible {
        start = sel_level + 1 - visible;
    }
    // Don't scroll past the point where the final column is at the right edge.
    let max_start = level_count.saturating_sub(visible);
    start.min(max_start)
}

/// Truncate a string to at most `max` characters, appending an ellipsis when
/// it was shortened. Operates on chars so it is UTF-8 safe.
fn truncate_str(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let char_count = s.chars().count();
    if char_count <= max {
        return s.to_string();
    }
    if max == 1 {
        return "\u{2026}".to_string();
    }
    let taken: String = s.chars().take(max - 1).collect();
    format!("{taken}\u{2026}")
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

/// Create a centered popup with fixed width and percentage height
fn centered_rect_fixed_width(fixed_width: u16, percent_y: u16, r: Rect) -> Rect {
    // Cap width to terminal width minus some margin
    let width = fixed_width.min(r.width.saturating_sub(4));

    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    // Calculate horizontal centering
    let horizontal_margin = r.width.saturating_sub(width) / 2;

    Rect {
        x: r.x + horizontal_margin,
        y: popup_layout[1].y,
        width,
        height: popup_layout[1].height,
    }
}

/// Capture a pane's content with history (ANSI escape sequences included) and
/// the metrics describing it, in one pass.
fn capture_tmux_pane_snapshot(
    window_name: &str,
    history_lines: i32,
    tmux_ops: &dyn TmuxOperations,
) -> PaneCapture {
    let content = tmux_ops.capture_pane_with_history(window_name, history_lines);

    // Get the cursor position and pane height to know where the "real" content ends
    // Lines below the cursor are unused pane buffer space
    let metrics = tmux_ops.pane_metrics(window_name);

    trim_pane_snapshot(crate::tmux::PaneSnapshot { content, metrics })
}

/// A trimmed pane capture: what the popup draws, plus where the cursor is in it.
///
/// The cursor's row travels with the content because trimming is what makes it
/// underivable later — see [`ShellPopup::cursor_line`].
type PaneCapture = (Vec<u8>, Option<crate::tmux::PaneMetrics>, Option<usize>);

/// Cut the unused pane buffer below the cursor off a capture.
///
/// Shared by both capture paths so they cannot disagree about what the popup is
/// shown — the whole point of the control-mode path is to be indistinguishable
/// from the subprocess one apart from its cost.
fn trim_pane_snapshot(snapshot: crate::tmux::PaneSnapshot) -> PaneCapture {
    let trim_info = snapshot.metrics.map(|m| m.trim_bounds());
    let (content, cursor_line) = shell_popup::trim_content_to_cursor(snapshot.content, trim_info);
    (content, snapshot.metrics, cursor_line)
}

/// Capture a pane for the popup: over the input broker's control connection when
/// there is one, otherwise the two `tmux` processes this has always cost.
///
/// The broker is asked first because it already holds a live `tmux -C` client
/// for keystrokes, and reusing it avoids the process startup that dominated the
/// delay between typing into a task pane and seeing the character appear. It
/// also flushes buffered keystrokes ahead of the capture, so a frame can never
/// be missing text the user has already typed.
fn capture_pane_for_popup(
    window_name: &str,
    history_lines: i32,
    input_sink: &dyn PaneInputSink,
    tmux_ops: &dyn TmuxOperations,
) -> PaneCapture {
    match input_sink.capture(window_name, crate::tmux::CaptureSpec::popup(history_lines)) {
        Some(snapshot) => trim_pane_snapshot(snapshot),
        None => capture_tmux_pane_snapshot(window_name, history_lines, tmux_ops),
    }
}

/// Windows that currently exist, as a set of `session:window` targets, or `None`
/// when tmux could not be asked.
///
/// The `Option` is the whole point and must not be flattened to an empty set.
/// The per-task check this replaces failed *safe* —
/// `!window_exists(sn).unwrap_or(true)` leaves a task alone when the check
/// errors — whereas an empty set reads as "every window is gone" and would mark
/// every running task `Exited` on one transient tmux hiccup. That is a visible,
/// wrong status change on the whole board, so a failed listing must mean
/// "unknown", not "none".
fn live_window_targets(tmux_ops: &dyn TmuxOperations) -> Option<std::collections::HashSet<String>> {
    tmux_ops
        .list_window_targets()
        .ok()
        .map(|targets| targets.into_iter().collect())
}

/// Has this task's tmux window gone away?
///
/// Split out because its **failure direction** is the whole subtlety: `None` for
/// the listing means tmux could not be asked, and must read as "leave the task
/// alone", never as "every window is gone". Getting that backwards marks a whole
/// board `Exited` on one transient tmux hiccup.
fn window_is_gone(session: Option<&str>, live: Option<&std::collections::HashSet<String>>) -> bool {
    match (session, live) {
        (Some(sn), Some(live)) => !live.contains(sn),
        _ => false,
    }
}

/// Read a pane as **plain text**, over the input connection when there is one.
///
/// The status refresh's counterpart to [`capture_pane_for_popup`]: no escapes,
/// no scrollback, no geometry — byte-identical to
/// [`TmuxOperations::capture_pane`], which is what the dialog matcher and the
/// content hash have always been fed.
///
/// Worth routing because this is the last per-task subprocess left on the status
/// refresh's timer: the fallback is a `tmux` process *per task*, and it scales
/// with the size of the board.
fn capture_pane_text(
    target: &str,
    input_sink: &dyn PaneInputSink,
    tmux_ops: &dyn TmuxOperations,
) -> Option<String> {
    if let Some(snapshot) = input_sink.capture(target, crate::tmux::CaptureSpec::text()) {
        return Some(String::from_utf8_lossy(&snapshot.content).into_owned());
    }
    tmux_ops.capture_pane(target).ok()
}

/// What [`generate_pr_description`] needs from a task, gathered on the main
/// thread so the generator itself has no `App` to borrow.
#[derive(Debug, Clone)]
pub(crate) struct PrInputs {
    pub title: String,
    pub description: Option<String>,
    pub worktree: Option<String>,
    /// The branch the PR targets; the diff is taken against its merge-base.
    pub base: String,
    /// Artifact files to read, relative to the worktree.
    pub artifact_paths: Vec<String>,
}

/// Generate a PR title and body with the task's agent.
///
/// The agent gets the task's description, its commits, its phase artifacts and
/// the diff against the merge-base with `base` (see
/// [`crate::tui::pr_description`]). When it fails or answers with nothing the
/// body is built deterministically from the same context. Either way the diff
/// stat is appended, folded.
pub(crate) fn generate_pr_description(
    inputs: &PrInputs,
    git_ops: &dyn GitOperations,
    agent_ops: &dyn AgentOperations,
    env: &[(String, String)],
) -> (String, String) {
    use crate::tui::pr_description as prd;

    let title = inputs.title.clone();
    let Some(worktree) = inputs.worktree.as_deref() else {
        return (title, inputs.description.clone().unwrap_or_default());
    };
    let worktree = Path::new(worktree);

    let ctx = prd::PrContext {
        title: inputs.title.clone(),
        description: inputs.description.clone(),
        base: inputs.base.clone(),
        commits: git_ops.log_from_base(worktree, &inputs.base),
        diff_stat: git_ops.diff_stat_from_base(worktree, &inputs.base),
        diff: git_ops.diff_from_base(worktree, &inputs.base),
        artifacts: prd::read_artifacts(worktree, &inputs.artifact_paths),
    };

    let prompt = prd::build_prompt(&ctx);
    let generated = match agent_ops.generate_text(worktree, &prompt, env) {
        Ok(text) => prd::clean_generated(&text),
        Err(e) => {
            tracing::warn!(error = %e, "PR description generation failed; using fallback");
            String::new()
        }
    };
    let description = if generated.is_empty() {
        prd::fallback_body(&ctx)
    } else {
        generated
    };

    (title, prd::assemble_body(&description, &ctx.diff_stat))
}

/// Translate a popup keystroke into a request for the pane input broker.
///
/// The split between [`PaneInput::Text`] and [`PaneInput::Key`] is the whole
/// point of the type: text goes out with `send-keys -l`, which suppresses tmux's
/// key-name lookup, and a key goes out without it, which is what makes `Enter`
/// an Enter.
///
/// An unmodified character is therefore **text**, not a key: `send-keys -t x
/// ";"` never reaches the pane, because a standalone semicolon is how tmux
/// separates commands and it is parsed as one. The same lookup is why a batched
/// run of characters cannot be sent as a key.
fn popup_key_input(target: &str, key: crossterm::event::KeyEvent) -> Option<PaneInput> {
    use crossterm::event::KeyModifiers;
    let has_alt = key.modifiers.contains(KeyModifiers::ALT);
    let has_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Shift is already reflected in the character crossterm reports, so it is
    // not a modifier prefix here — `C-A` and `C-a` are different keys to tmux,
    // but `A` alone is just the character.
    if let KeyCode::Char(c) = key.code {
        if !has_ctrl && !has_alt {
            return Some(PaneInput::Text {
                target: target.to_string(),
                text: c.to_string(),
            });
        }
    }

    let base = match key.code {
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "Enter".to_string(),
        KeyCode::Esc => "Escape".to_string(),
        KeyCode::Backspace => "BSpace".to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::Up => "Up".to_string(),
        KeyCode::Down => "Down".to_string(),
        KeyCode::Left => "Left".to_string(),
        KeyCode::Right => "Right".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PageUp".to_string(),
        KeyCode::PageDown => "PageDown".to_string(),
        KeyCode::Delete => "DC".to_string(),
        KeyCode::Insert => "IC".to_string(),
        KeyCode::F(n) => format!("F{}", n),
        _ => return None,
    };

    let key_str = match (has_ctrl, has_alt) {
        (true, true) => format!("C-M-{}", base),
        (true, false) => format!("C-{}", base),
        (false, true) => format!("M-{}", base),
        (false, false) => base,
    };

    Some(PaneInput::Key {
        target: target.to_string(),
        key: key_str,
    })
}

/// Hand one request to the broker, surfacing the two ways that can fail.
///
/// Takes the sink and the warning slot rather than `&mut App` on purpose: it is
/// called with the popup mutably borrowed, and these are disjoint fields.
///
/// A full queue is **not** retried synchronously. Sending it now would put this
/// key ahead of everything already queued, and a keystroke arriving out of order
/// is worse than one that visibly did not arrive — so the queued prefix is kept
/// and the user is told.
fn forward_pane_input(
    sink: &dyn PaneInputSink,
    warning: &mut Option<(String, Instant)>,
    input: PaneInput,
) {
    match sink.send(input) {
        Ok(()) => {}
        Err(InputError::QueueFull) => {
            tracing::warn!("pane input queue full; keystroke dropped");
            *warning = Some((
                "Input is backing up; a keystroke was dropped rather than sent out of order."
                    .to_string(),
                Instant::now(),
            ));
        }
        Err(InputError::Disconnected) => {
            tracing::error!("pane input broker stopped");
            *warning = Some((
                "Pane input is not running; restart agtx to type into task panes.".to_string(),
                Instant::now(),
            ));
        }
        // `send` is an enqueue and cannot time out. The arm exists because the
        // variant shares an error type with `flush_sync`, which can.
        Err(InputError::Timeout) => {
            tracing::debug!("pane input enqueue reported a timeout");
        }
    }
}

/// Deliver everything queued and wait for tmux to have executed it.
///
/// Used before agtx does a synchronous tmux operation of its own on this thread:
/// that travels a different socket, so without the wait it can overtake keys the
/// user typed a moment earlier. The wait is bounded — see `FLUSH_SYNC_TIMEOUT` —
/// and reaching the bound means the ordering was not achieved, which is worth a
/// word to the user rather than a silent shrug.
fn flush_pane_input_sync(sink: &dyn PaneInputSink, warning: &mut Option<(String, Instant)>) {
    match sink.flush_sync() {
        Ok(()) => {}
        Err(InputError::Timeout) => {
            tracing::warn!("pane input did not drain before a synchronous tmux operation");
            *warning = Some((
                "tmux is slow to accept input — your last keystrokes may arrive late.".to_string(),
                Instant::now(),
            ));
        }
        Err(e) => tracing::debug!(error = %e, "acknowledged flush failed"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupScroll {
    Up(i32),
    Down(i32),
    Bottom,
}

/// The scroll chords, in one place.
///
/// Every scrollable surface in agtx reads them from here — the task pane and
/// the `?` overlay — so a user who learns `C-d` once does not find it inert
/// somewhere else, and the two cannot drift apart.
fn scroll_action_for(key: crossterm::event::KeyEvent) -> Option<PopupScroll> {
    let ctrl = key
        .modifiers
        .contains(crossterm::event::KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('p') | KeyCode::Up if ctrl => Some(PopupScroll::Up(5)),
        KeyCode::Char('n') | KeyCode::Down if ctrl => Some(PopupScroll::Down(5)),
        KeyCode::Char('u') if ctrl => Some(PopupScroll::Up(20)),
        KeyCode::PageUp => Some(PopupScroll::Up(20)),
        KeyCode::Char('d') if ctrl => Some(PopupScroll::Down(20)),
        KeyCode::PageDown => Some(PopupScroll::Down(20)),
        KeyCode::Char('g') if ctrl => Some(PopupScroll::Bottom),
        _ => None,
    }
}

/// Apply one logical popup scroll action to whichever component owns history.
///
/// A pane in the alternate screen keeps no tmux scrollback (`history_size == 0`),
/// so the session's history is the agent's, not ours. Rather than move a
/// one-screen buffer by zero lines and print a line number to match, agtx sends
/// the agent a key that scrolls *its* view.
///
/// **Never `Up`/`Down`.** Measured against Claude
/// Code 2.1.251: in its detailed transcript view (`ctrl+o`) all four scroll, but
/// in the main view `Up` recalls a previous prompt **into the composer** —
/// overwriting whatever the user had typed — while `PageUp` is inert. A scroll
/// key that silently rewrites the user's half-typed message is worse than one
/// that does nothing, so `C-n/p` use the safe Page Down/Up translation.
///
/// The chord is **translated, never passed through**, for the same reason:
/// forwarding a raw `C-d` would be an EOF that can end the session, and `C-u`
/// would kill the line in the composer.
fn handle_popup_scroll(
    popup: &mut ShellPopup,
    sink: &dyn PaneInputSink,
    warning: &mut Option<(String, Instant)>,
    target: &str,
    action: PopupScroll,
) {
    if popup.has_scrollback() {
        match action {
            PopupScroll::Up(lines) => popup.scroll_up(lines),
            PopupScroll::Down(lines) => popup.scroll_down(lines),
            PopupScroll::Bottom => popup.scroll_to_bottom(),
        }
        return;
    }

    let key = match action {
        PopupScroll::Up(_) => "PageUp",
        PopupScroll::Down(_) => "PageDown",
        PopupScroll::Bottom => "End",
    };
    forward_pane_input(
        sink,
        warning,
        PaneInput::Key {
            target: target.to_string(),
            key: key.to_string(),
        },
    );
}

/// Address a window the way every tmux command in agtx should: `session:window`.
///
/// A **bare** window name is resolved inside whichever session the issuing
/// client is bound to — the attached session for a control client, the
/// most-recently-used one for a subprocess. Neither is reliably this project's
/// after a project switch, and `orchestrator` is a window name every project
/// session has, so a bare target could deliver a keystroke to the wrong
/// project's agent. Qualifying makes the target absolute.
fn pane_target(session: &str, window: &str) -> String {
    if window.contains(':') {
        // Already qualified — the orchestrator builds its target this way.
        return window.to_string();
    }
    format!("{session}:{window}")
}

/// Is the persistent control-mode backend on for this run?
///
/// On unless `AGTX_TMUX_CONTROL` says otherwise. There is no config field: a
/// failed or lost connection already falls back to the subprocess backend on its
/// own, so the only thing a persisted setting could add is a second, staler copy
/// of that decision. The variable stays as a one-run escape hatch, so a bug
/// report can be bisected across the two lanes without editing anything.
fn control_mode_enabled() -> bool {
    control_mode_from_env(std::env::var("AGTX_TMUX_CONTROL").ok().as_deref())
}

/// The policy half, split from the read so it can be tested without touching
/// the process environment. `setenv` is not thread-safe against a concurrent
/// `getenv`, and `cargo test` runs hundreds of tests in parallel threads — a
/// test that mutates a global to check a `match` is a race for no reason.
fn control_mode_from_env(value: Option<&str>) -> bool {
    !matches!(value, Some("0") | Some("false") | Some("no"))
}

/// How fresh the popup's view of its pane is while the **user is typing**.
///
/// It means two different things depending on how the watcher is being driven:
/// under push it is a *rate limit* — the ceiling on how often a paint may cause
/// a capture — and on the poll fallback it is the sampling period itself.
///
/// Either way it is the term a keystroke's echo latency is made of, which is
/// only true because a capture over the control connection is cheap where two
/// `tmux` processes were not. Its cost is paid on the far side — a capture makes
/// the tmux server format the whole pane — so this is not free to lower. [`PANE_OUTPUT_MIN_INTERVAL`] is the same ceiling for the agent's own
/// output, where nobody is waiting on a single frame.
const SHELL_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Scrollback lines a popup capture asks for **when the user has scrolled up**.
///
/// A pane in the alternate screen — where full-screen agent UIs live — has none,
/// and returns just the visible rows regardless of this.
const SHELL_POPUP_CAPTURE_LINES: i32 = 500;

/// Scrollback lines to ask for while the popup sits **at the bottom**.
///
/// Only the visible rows are rendered there, so the rest is fetched, formatted
/// by the tmux server, compared and parsed for nothing. Not zero, because the
/// first `C-u` needs somewhere to scroll to: 100 lines is ~3 pages, and by the
/// time the user scrolls past that the deeper capture has arrived.
///
/// Worth nothing for the agents that matter today — they take the alternate
/// screen, where `history_size` is 0 and every depth returns the same bytes. It
/// is for a pane that *does* accumulate history, where the deeper capture is
/// many times the size of the screen being rendered.
const SHELL_POPUP_TAIL_LINES: i32 = 100;

/// How deep the watcher should capture, given where the popup is scrolled.
fn popup_capture_depth(scroll_offset: i32) -> i32 {
    if scroll_offset < 0 {
        SHELL_POPUP_CAPTURE_LINES
    } else {
        SHELL_POPUP_TAIL_LINES
    }
}

/// What the **poll fallback** slows to once a pane has stopped changing.
///
/// Only reached when push is unavailable ([`attach_pane_push`]); with an output
/// watch attached, a still pane produces no captures at all and this never
/// applies. Once a pane has been unchanged for [`PANE_IDLE_ROUNDS`] nobody is
/// waiting on a millisecond, and this much staleness is invisible. A keystroke
/// pokes the watcher back
/// to [`SHELL_REFRESH_INTERVAL`] before the character is even delivered, so the
/// first character after a pause is as prompt as the tenth.
const PANE_IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// How long the watcher waits for a paint that never comes.
///
/// Under push this replaces the poll interval entirely, so it is a **safety
/// net**, not a cadence: `%output` says bytes reached the pty, not that the
/// rendered pane differs, and the converse happens too — a repaint with no new
/// bytes still changes what `capture-pane` returns. A missed signal is otherwise
/// invisible, because the popup simply stops updating. Same reasoning as
/// [`REDRAW_BACKSTOP`], and if it is ever what makes the popup look right,
/// something above it is wrong.
const PANE_PUSH_BACKSTOP: std::time::Duration = std::time::Duration::from_millis(500);

/// Slowest a capture may be driven by the **agent painting**, as opposed to by
/// the user typing.
///
/// The two deserve different answers. Nobody reads text scrolling past frame by
/// frame, but everybody notices their own keystroke arriving late — so the
/// agent's output is sampled at a readable rate while typing keeps
/// [`SHELL_REFRESH_INTERVAL`].
///
/// Not a micro-optimisation: one shared ceiling makes a pane painting flat out
/// cost more than polling would. Every frame is a `capture-pane`, and a capture
/// makes the tmux server format the whole pane.
const PANE_OUTPUT_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// How long after a keystroke captures stay on the fast cadence.
///
/// A keystroke's echo does not arrive with the keystroke: the key reaches the
/// pane almost immediately, the agent repaints a little later, and *that* is
/// what the watcher sees — as a paint, indistinguishable from the agent's own
/// output.
/// Rate-limiting paints to [`PANE_OUTPUT_MIN_INTERVAL`] without this window would
/// therefore delay the echo of every character by that much, which is the one
/// thing this whole lane exists to avoid.
const PANE_TYPING_WINDOW: std::time::Duration = std::time::Duration::from_millis(250);

/// How long to wait before trying to attach an output watch again.
///
/// Attaching costs two `tmux` processes (the pane id, then the client), and the
/// attempt sits in a loop that runs every [`SHELL_REFRESH_INTERVAL`]. A popup
/// left open on a window that has since closed would otherwise spawn a hundred
/// processes a second — the exact cost this whole change removes, reintroduced
/// through the failure path.
const PANE_PUSH_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Unchanged captures before the poll fallback backs off.
///
/// Counted in rounds, so the wall-clock settling time is this times
/// [`SHELL_REFRESH_INTERVAL`] — change one and the other moves with it. It only
/// has to outlast the gap between two keystrokes.
const PANE_IDLE_ROUNDS: u32 = 40;

/// How often periodic work runs: the MCP transition queue, the session refresh,
/// the spinner, expiring warnings.
///
/// What matters is that it is *decoupled* from input, so none of it speeds up
/// because the user is typing. Anything wanting a slower rate keeps its own
/// interval — see [`TRANSITION_POLL_INTERVAL`].
const HOUSEKEEPING_TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// How long the screen may go unpainted while nothing reports a change.
const REDRAW_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(1);

/// How often the MCP transition queue is read.
///
/// A SQLite query, so it does not belong on the housekeeping tick — ten times a
/// second, forever, whether or not anything is connected. A queued transition is
/// not latency-critical: it is a request to move a task between columns, and the
/// phase status it acts on is itself refreshed on a 2-second cache.
const TRANSITION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a claimed-but-unfinished transition request must sit before another
/// instance may take it over.
///
/// The window has to clear the longest legitimate wait for the serialized setup
/// slot — a queued task waits out every setup ahead of it — while still
/// recovering promptly from a TUI that died holding a queue. Five minutes is
/// well past a normal setup and well inside the hour after which
/// `cleanup_old_transition_requests` deletes the row unexecuted.
const RECLAIM_CLAIMS_AFTER: chrono::Duration = chrono::Duration::minutes(5);

/// Where the last review's end point is recorded, inside a task's `.agtx/`.
/// Read by the review skill; see [`mark_reviewed_point`].
const REVIEWED_AT_FILE: &str = "reviewed-at";

/// How long a phase status is trusted before the refresh looks again.
const PHASE_STATUS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a warning banner stays up.
const WARNING_MESSAGE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Why the event loop woke up.
///
/// Terminal input and pane content arrive on separate threads and are merged
/// into one channel, so the loop can block on both at once instead of polling
/// each on a timer.
enum Wake {
    Input(Event),
    Pane {
        window: String,
        content: Vec<u8>,
        /// Parsed on the watcher thread — see `ShellPopup::cached_lines`.
        lines: Vec<Line<'static>>,
        metrics: Option<crate::tmux::PaneMetrics>,
        /// Where the cursor is in `content` — see `ShellPopup::cursor_line`.
        cursor_line: Option<usize>,
    },
}

/// Which pane the watcher should be capturing, if any.
///
/// A condvar rather than a channel because the watcher spends most of its life
/// waiting on exactly one of two things — a target to appear, or its next
/// capture — and both are this same wait. With no popup open it blocks
/// indefinitely and costs nothing.
#[derive(Default)]
struct PaneWatch {
    inner: Mutex<PaneWatchState>,
    cv: Condvar,
}

#[derive(Default)]
struct PaneWatchState {
    target: Option<String>,
    /// tmux pane id of `target` (`%7`), matched against `%output` notifications.
    /// `None` means push is unavailable for this pane and the timer runs.
    pane_id: Option<String>,
    /// Scrollback depth to capture — see [`popup_capture_depth`].
    history_lines: i32,
    /// Bumped to make the watcher capture now, at the fast cadence.
    poke: u64,
    /// Bumped by the output watch every time *this* pane paints.
    signal: u64,
    stopped: bool,
}

impl PaneWatch {
    /// Point the watcher at `target` (or nothing). Cheap enough to call every
    /// iteration, which is the point: no popup call site has to remember to.
    fn follow(&self, target: Option<&str>, history_lines: i32) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        if state.target.as_deref() == target {
            if state.history_lines != history_lines {
                // The user scrolled: re-capture at the new depth now, rather
                // than leaving them looking at a buffer with nothing above it.
                state.history_lines = history_lines;
                state.poke = state.poke.wrapping_add(1);
                drop(state);
                self.cv.notify_all();
            }
            return;
        }
        state.history_lines = history_lines;
        state.target = target.map(str::to_string);
        // The id belongs to the old pane; the watcher resolves the new one.
        state.pane_id = None;
        state.poke = state.poke.wrapping_add(1);
        drop(state);
        self.cv.notify_all();
    }

    /// Record that `pane_id` painted. Called from the output-watch reader
    /// thread, for **every** pane in the session, so it filters before waking.
    fn mark_output(&self, pane_id: &str) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        if state.pane_id.as_deref() != Some(pane_id) {
            return;
        }
        state.signal = state.signal.wrapping_add(1);
        drop(state);
        self.cv.notify_all();
    }

    /// Wait for a poke, a paint, a target change or `wait` to elapse, and report
    /// whether a **poke** was what ended it. `None` means stop.
    ///
    /// A method, not an inline block, because the lock must not outlive the
    /// wait: the watcher takes it again immediately afterwards for the rate
    /// limit, and `Mutex` is not reentrant. Inline, the arm that does not hand
    /// its guard to `wait_timeout` kept the guard alive for the rest of the
    /// iteration and the watcher deadlocked against itself — holding the very
    /// lock the UI thread calls [`follow`](Self::follow) on every iteration, so
    /// the whole TUI froze. Here the guard cannot escape the call.
    fn wait_for_change(
        &self,
        poke: u64,
        signal: u64,
        wait: std::time::Duration,
    ) -> Option<WaitOutcome> {
        let Ok(state) = self.inner.lock() else {
            return None;
        };
        if state.stopped {
            return None;
        }
        if state.poke != poke || state.signal != signal {
            // Something landed while the capture was in flight; no reason to wait.
            return Some(WaitOutcome {
                poked: state.poke != poke,
                skipped: true,
            });
        }
        let Ok((state, _)) = self.cv.wait_timeout(state, wait) else {
            return None;
        };
        if state.stopped {
            return None;
        }
        Some(WaitOutcome {
            poked: state.poke != poke,
            skipped: false,
        })
    }

    /// Hold off for `wait`, unless a poke arrives first. `None` means stop.
    ///
    /// Same reasoning as [`wait_for_change`](Self::wait_for_change): the guard
    /// stays inside the call. A plain sleep would be simpler and wrong — it would
    /// hold the ceiling meant for the agent's paints against the user's own echo.
    ///
    /// **It has to resume the wait**, which a single `wait_timeout` does not: the
    /// condvar is shared with [`mark_output`](Self::mark_output), so a paint
    /// notifies it, and returning there releases the ceiling to the very thing
    /// it is a ceiling *on*. A pane painting flat out then drives one capture per
    /// notification — exactly what [`PANE_OUTPUT_MIN_INTERVAL`] exists to stop —
    /// and no wait longer than the gap between two paints is ever served.
    fn wait_out_rate_limit(&self, wait: std::time::Duration) -> Option<bool> {
        let deadline = Instant::now() + wait;
        let Ok(mut state) = self.inner.lock() else {
            return None;
        };
        let before = state.poke;
        loop {
            if state.stopped {
                return None;
            }
            if state.poke != before {
                return Some(true);
            }
            // `None` once the deadline is behind us: the ceiling has been served.
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Some(false);
            };
            let Ok((next, _)) = self.cv.wait_timeout(state, remaining) else {
                return None;
            };
            state = next;
        }
    }

    fn set_pane_id(&self, pane_id: Option<String>) {
        if let Ok(mut state) = self.inner.lock() {
            state.pane_id = pane_id;
        }
    }

    /// Capture now and go back to the fast cadence: the user just typed.
    fn poke(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.poke = state.poke.wrapping_add(1);
        }
        self.cv.notify_all();
    }

    fn stop(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.stopped = true;
        }
        self.cv.notify_all();
    }

    /// The pane being followed. Tests read it to assert what a popup follows.
    #[cfg(test)]
    fn target(&self) -> Option<String> {
        self.inner.lock().ok().and_then(|s| s.target.clone())
    }

    /// Pokes issued so far. Tests read it to assert that following the same
    /// target twice is not a poke; the watcher reads `state.poke` directly.
    #[cfg(test)]
    fn poke_count(&self) -> u64 {
        self.inner.lock().map(|s| s.poke).unwrap_or(0)
    }

    /// Paint signals accepted so far. Tests read it to assert the filtering.
    #[cfg(test)]
    fn signal_count(&self) -> u64 {
        self.inner.lock().map(|s| s.signal).unwrap_or(0)
    }
}

/// How a [`PaneWatch::wait_for_change`] ended.
struct WaitOutcome {
    /// The user typed. Puts the watcher back on the fast cadence.
    poked: bool,
    /// There was no wait at all: a poke or a paint had already landed while the
    /// capture was in flight, so the pane is known to be moving.
    skipped: bool,
}

/// Is this capture different from the last one the watcher sent?
///
/// Geometry counts as much as content: a cursor that moved without the text
/// changing still has to be repainted, and a capture whose target has changed is
/// not this pane's content at all.
fn pane_capture_changed(
    last: &Option<(String, Vec<u8>, Option<crate::tmux::PaneMetrics>)>,
    target: &str,
    content: &[u8],
    metrics: &Option<crate::tmux::PaneMetrics>,
) -> bool {
    match last {
        Some((window, seen, seen_metrics)) => {
            window != target || seen != content || seen_metrics != metrics
        }
        None => true,
    }
}

/// Still rounds to carry into the next wait.
///
/// A poke resets the count, and that is not bookkeeping — it is the half of the
/// back-off that makes it safe. The capture a poke triggers runs *before* the
/// keystroke that caused it has reached the pane and been echoed, so it sees
/// nothing new; without the reset the watcher would then wait out another idle
/// interval and the character would appear a whole one late.
fn pane_watch_rounds_after_wait(unchanged_rounds: u32, poked: bool) -> u32 {
    if poked {
        0
    } else {
        unchanged_rounds
    }
}

/// How long to wait before the next capture, given how long the pane has been
/// still. See [`PANE_IDLE_INTERVAL`] for why this has two speeds.
fn pane_watch_interval(unchanged_rounds: u32) -> std::time::Duration {
    if unchanged_rounds >= PANE_IDLE_ROUNDS {
        PANE_IDLE_INTERVAL
    } else {
        SHELL_REFRESH_INTERVAL
    }
}

/// Read terminal events on their own thread.
///
/// `event::read()` blocks, which is exactly what is wanted now: the loop learns
/// about a keystroke when there is one instead of asking every few milliseconds.
fn spawn_terminal_reader(tx: mpsc::Sender<Wake>) {
    let _ = std::thread::Builder::new()
        .name("agtx-terminal-input".to_string())
        .spawn(move || loop {
            match crossterm::event::read() {
                Ok(event) => {
                    if tx.send(Wake::Input(event)).is_err() {
                        break;
                    }
                }
                // The terminal is gone; the loop's channel will disconnect and
                // it will quit on its own.
                Err(e) => {
                    tracing::debug!(error = %e, "terminal input reader stopped");
                    break;
                }
            }
        });
}

/// Capture the open popup's pane, and wake the loop **only when it changed**.
///
/// Comparing here rather than in the loop is what makes an idle popup free: an
/// agent that is painting nothing produces no wake-ups at all, so no frame is
/// drawn and no capture is re-parsed.
///
/// **How it learns the pane painted** has two modes, and the second is not a
/// degraded copy of the first — it is the whole design when control mode is off:
///
/// - **push**, when an [`OutputWatch`](crate::tmux::OutputWatch) is attached:
///   the thread sleeps until tmux says *this* pane produced output. Typing at
///   human speed changes the pane 5–8 times a second where the timer sampled it
///   100 times, so most of those captures found nothing new; push removes
///   exactly that waste.
/// - **poll**, otherwise: the historical timer, fast while the pane changes and
///   backing off once it settles.
///
/// Under push, `SHELL_REFRESH_INTERVAL` stops being a poll period and becomes a
/// **rate limit**. The signal removes the floor — no capture when nothing
/// happened — while the interval keeps the ceiling, because a pane painting flat
/// out notifies far faster than it is worth capturing.
fn spawn_pane_watcher(
    watch: Arc<PaneWatch>,
    tx: mpsc::Sender<Wake>,
    input_sink: Arc<dyn PaneInputSink>,
    tmux_ops: Arc<dyn TmuxOperations>,
) {
    let _ = std::thread::Builder::new()
        .name("agtx-pane-watch".to_string())
        .spawn(move || {
            let mut last: Option<(String, Vec<u8>, Option<crate::tmux::PaneMetrics>)> = None;
            let mut unchanged: u32 = 0;
            let mut push: Option<PanePush> = None;
            let mut push_retry_at: Option<Instant> = None;
            let mut watched_target = String::new();
            // When the user last typed, which decides how fast paints are
            // sampled — see `PANE_TYPING_WINDOW`.
            let mut last_keystroke: Option<Instant> = None;
            loop {
                // With no popup open, release the output watch so tmux mirrors
                // nothing for a session nobody is looking at.
                //
                // Outside the lock, never under it: dropping the watch closes a
                // tmux client and reaps the child, and the UI thread calls
                // `follow()` on this same mutex every iteration — so holding it
                // here stalls the whole TUI until that client exits.
                if watch
                    .inner
                    .lock()
                    .map(|state| state.target.is_none())
                    .unwrap_or(true)
                {
                    push = None;
                }
                // Then wait for something to watch. No popup open is the common
                // case, and costs one blocked thread and nothing else.
                let (target, poke, signal, history_lines) = {
                    let Ok(mut state) = watch.inner.lock() else {
                        return;
                    };
                    while state.target.is_none() && !state.stopped {
                        let Ok(next) = watch.cv.wait(state) else {
                            return;
                        };
                        state = next;
                    }
                    if state.stopped {
                        return;
                    }
                    (
                        state.target.clone(),
                        state.poke,
                        state.signal,
                        state.history_lines,
                    )
                };
                let Some(target) = target else { continue };

                if target != watched_target {
                    // A new pane deserves an immediate attempt rather than
                    // whatever backoff the previous one had accumulated.
                    push_retry_at = None;
                    watched_target = target.clone();
                }
                push =
                    attach_pane_push(push, &target, &watch, tmux_ops.as_ref(), &mut push_retry_at);

                let captured_at = Instant::now();
                let (content, metrics, cursor_line) = capture_pane_for_popup(
                    &target,
                    history_lines,
                    input_sink.as_ref(),
                    tmux_ops.as_ref(),
                );
                if pane_capture_changed(&last, &target, &content, &metrics) {
                    unchanged = 0;
                    last = Some((target.clone(), content.clone(), metrics));
                    // Parsed here, off the thread that handles keystrokes, and
                    // once per *change* rather than once per frame.
                    let lines = parse_ansi_to_lines(&content);
                    if tx
                        .send(Wake::Pane {
                            window: target,
                            content,
                            lines,
                            metrics,
                            cursor_line,
                        })
                        .is_err()
                    {
                        return;
                    }
                } else {
                    unchanged = unchanged.saturating_add(1);
                }

                let pushing = push.is_some();
                // Under push there is nothing to poll for: the next capture is
                // caused by the pane painting, and this is only the net for a
                // signal that never came.
                let wait = if pushing {
                    PANE_PUSH_BACKSTOP
                } else {
                    pane_watch_interval(unchanged)
                };
                // A poke, a paint, or a target change ends the wait early, so
                // backing off never costs the first keystroke after a pause.
                //
                // A poke also puts the watcher back on the fast cadence, and
                // that half is not optional: the capture a poke triggers runs
                // *before* the key it announced has reached the pane and been
                // echoed, so it sees no change. Without the reset the next wait
                // would be the slow one again and the echo would arrive a whole
                // idle interval late — the back-off charging exactly what it
                // was built not to.
                let Some(outcome) = watch.wait_for_change(poke, signal, wait) else {
                    return;
                };
                if outcome.skipped {
                    // The pane is moving; do not let a back-off accumulate.
                    unchanged = 0;
                }
                let poked = outcome.poked;
                if poked {
                    last_keystroke = Some(Instant::now());
                }
                unchanged = pane_watch_rounds_after_wait(unchanged, poked);

                // The rate limit, under push only — polling already paces itself.
                //
                // Waited on the condvar rather than slept, so a keystroke still
                // gets through: a plain sleep here would hold the ceiling meant
                // for the *agent's* paints against the user's own echo, adding up
                // to `PANE_OUTPUT_MIN_INTERVAL` to the first character typed
                // after a pause.
                if let Some(remaining) = push_rate_limit_wait(
                    pushing,
                    captured_at.elapsed(),
                    last_keystroke.map(|at| at.elapsed()),
                ) {
                    let Some(poked_during_limit) = watch.wait_out_rate_limit(remaining) else {
                        return;
                    };
                    if poked_during_limit {
                        last_keystroke = Some(Instant::now());
                    }
                }
            }
        });
}

/// How long to hold off the next capture, given how long ago the last one
/// started. `None` means capture now.
///
/// Only meaningful under push: it turns `SHELL_REFRESH_INTERVAL` from "how often
/// to look" into "no more often than this", which is what stops a pane painting
/// flat out from driving one capture per notification.
fn push_rate_limit_wait(
    pushing: bool,
    since_last_capture: std::time::Duration,
    since_last_keystroke: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    if !pushing {
        return None;
    }
    let floor = match since_last_keystroke {
        // The user is typing: their own echo is what is being waited on.
        Some(since) if since < PANE_TYPING_WINDOW => SHELL_REFRESH_INTERVAL,
        // Nobody is waiting on a single frame of the agent's output.
        _ => PANE_OUTPUT_MIN_INTERVAL,
    };
    if since_last_capture >= floor {
        return None;
    }
    Some(floor - since_last_capture)
}

/// The output-watch connection for the pane currently being followed.
struct PanePush {
    /// Session the watch is attached to. `%output` never crosses sessions, so a
    /// popup in another session needs a different client.
    session: String,
    watch: crate::tmux::OutputWatch,
}

/// Keep the output watch pointed at `target`'s session, reconnecting when the
/// popup moves and giving up — to the timer — when tmux will not cooperate.
///
/// `None` is a supported state, not a failure: `AGTX_TMUX_CONTROL=0`, a tmux
/// that refuses the attach, and a pane whose id cannot be read all land here and
/// get the poll path instead.
fn attach_pane_push(
    current: Option<PanePush>,
    target: &str,
    watch: &Arc<PaneWatch>,
    tmux_ops: &dyn TmuxOperations,
    retry_at: &mut Option<Instant>,
) -> Option<PanePush> {
    if !control_mode_enabled() || !output_push_enabled() {
        return None;
    }
    let session = pane_push_session(target);
    if let Some(push) = current {
        if push.session == session && push.watch.alive() {
            return Some(push);
        }
        // Dropping it closes the client, so nothing stays mirrored for a session
        // nobody is looking at.
        // Also outside any lock, for the same reason: this runs on the watcher
        // thread with nothing held, and closing the client can take a moment.
        drop(push);
        // A watch that died is retried like a first attempt, not immediately.
        *retry_at = Some(Instant::now() + PANE_PUSH_RETRY);
        return None;
    }
    // Both steps below spawn a `tmux` process, and this runs once per watcher
    // iteration. Without a backoff, a popup left open on a window that has since
    // closed would spawn them continuously — far worse than the polling this
    // replaces.
    if let Some(at) = retry_at {
        if Instant::now() < *at {
            return None;
        }
    }
    *retry_at = Some(Instant::now() + PANE_PUSH_RETRY);
    // The id is what every `%output` line is matched against; without it the
    // watch could only say "some pane in this session painted", which is not a
    // signal — it would fire on every other task's output.
    let pane_id = tmux_ops.pane_id(target)?;
    watch.set_pane_id(Some(pane_id));

    let signal_watch = Arc::clone(watch);
    match crate::tmux::OutputWatch::connect(crate::tmux::agent_server(), &session, move |id| {
        signal_watch.mark_output(id);
    }) {
        Ok(client) => {
            tracing::debug!(session, "pane output watch attached");
            *retry_at = None;
            Some(PanePush {
                session,
                watch: client,
            })
        }
        Err(e) => {
            tracing::debug!(error = %e, "pane output watch unavailable; polling instead");
            watch.set_pane_id(None);
            None
        }
    }
}

/// Is `%output` push on for this run?
///
/// On unless `AGTX_TMUX_PUSH` says otherwise, and there is no config field for
/// the same reason [`control_mode_enabled`] has none: an attach that fails falls
/// back to polling on its own, so a persisted setting could only hold a staler
/// copy of a decision made at runtime. The escape hatch exists because a bug
/// report needs to bisect the two capture lanes — push against poll — the way
/// `AGTX_TMUX_CONTROL` bisects the two input lanes.
fn output_push_enabled() -> bool {
    control_mode_from_env(std::env::var("AGTX_TMUX_PUSH").ok().as_deref())
}

/// The session half of a `session:window` target — the only thing `%output` is
/// scoped to, so it is what decides whether an existing watch can be reused.
fn pane_push_session(target: &str) -> String {
    target
        .split_once(':')
        .map(|(session, _)| session)
        .unwrap_or(target)
        .to_string()
}

/// Parse ANSI escape sequences to ratatui Lines with colors
fn parse_ansi_to_lines(bytes: &[u8]) -> Vec<Line<'static>> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_style = Style::default();

    for line_str in text.lines() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut current_text = String::new();
        let mut chars = line_str.chars().peekable();

        while let Some(c) = chars.next() {
            if c == '\x1b' {
                // Start of escape sequence
                if !current_text.is_empty() {
                    spans.push(Span::styled(current_text.clone(), current_style));
                    current_text.clear();
                }

                // Parse escape sequence
                if chars.peek() == Some(&'[') {
                    chars.next(); // consume '['
                    let mut seq = String::new();
                    while let Some(&ch) = chars.peek() {
                        if ch.is_ascii_digit() || ch == ';' {
                            seq.push(chars.next().unwrap());
                        } else {
                            break;
                        }
                    }
                    // Get the final character
                    if let Some(final_char) = chars.next() {
                        if final_char == 'm' {
                            // SGR sequence - parse color codes
                            current_style = parse_sgr(&seq, current_style);
                        }
                    }
                }
            } else {
                current_text.push(c);
            }
        }

        if !current_text.is_empty() {
            spans.push(Span::styled(current_text, current_style));
        }

        if spans.is_empty() {
            lines.push(Line::from(""));
        } else {
            lines.push(Line::from(spans));
        }
    }

    lines
}

/// Parse SGR (Select Graphic Rendition) codes
fn parse_sgr(seq: &str, mut style: Style) -> Style {
    if seq.is_empty() {
        return Style::default();
    }

    let codes: Vec<u8> = seq.split(';').filter_map(|s| s.parse().ok()).collect();

    let mut i = 0;
    while i < codes.len() {
        match codes[i] {
            0 => style = Style::default(),
            1 => style = style.bold(),
            2 => style = style.dim(),
            3 => style = style.italic(),
            4 => style = style.underlined(),
            7 => style = style.reversed(),
            // Foreground colors
            30 => style = style.fg(Color::Black),
            31 => style = style.fg(Color::Red),
            32 => style = style.fg(Color::Green),
            33 => style = style.fg(Color::Yellow),
            34 => style = style.fg(Color::Blue),
            35 => style = style.fg(Color::Magenta),
            36 => style = style.fg(Color::Cyan),
            37 => style = style.fg(Color::Gray),
            39 => style = style.fg(Color::Reset),
            90 => style = style.fg(Color::DarkGray),
            91 => style = style.fg(Color::LightRed),
            92 => style = style.fg(Color::LightYellow),
            93 => style = style.fg(Color::LightYellow),
            94 => style = style.fg(Color::LightBlue),
            95 => style = style.fg(Color::LightMagenta),
            96 => style = style.fg(Color::LightCyan),
            97 => style = style.fg(Color::White),
            // Background colors
            40 => style = style.bg(Color::Black),
            41 => style = style.bg(Color::Red),
            42 => style = style.bg(Color::Green),
            43 => style = style.bg(Color::Yellow),
            44 => style = style.bg(Color::Blue),
            45 => style = style.bg(Color::Magenta),
            46 => style = style.bg(Color::Cyan),
            47 => style = style.bg(Color::Gray),
            49 => style = style.bg(Color::Reset),
            100 => style = style.bg(Color::DarkGray),
            101 => style = style.bg(Color::LightRed),
            102 => style = style.bg(Color::LightYellow),
            103 => style = style.bg(Color::LightYellow),
            104 => style = style.bg(Color::LightBlue),
            105 => style = style.bg(Color::LightMagenta),
            106 => style = style.bg(Color::LightCyan),
            107 => style = style.bg(Color::White),
            // 256-color mode: 38;5;n or 48;5;n
            38 if i + 2 < codes.len() && codes[i + 1] == 5 => {
                style = style.fg(Color::Indexed(codes[i + 2]));
                i += 2;
            }
            48 if i + 2 < codes.len() && codes[i + 1] == 5 => {
                style = style.bg(Color::Indexed(codes[i + 2]));
                i += 2;
            }
            // RGB mode: 38;2;r;g;b or 48;2;r;g;b
            38 if i + 4 < codes.len() && codes[i + 1] == 2 => {
                style = style.fg(Color::Rgb(codes[i + 2], codes[i + 3], codes[i + 4]));
                i += 4;
            }
            48 if i + 4 < codes.len() && codes[i + 1] == 2 => {
                style = style.bg(Color::Rgb(codes[i + 2], codes[i + 3], codes[i + 4]));
                i += 4;
            }
            _ => {}
        }
        i += 1;
    }

    style
}

/// Display width of a single character, matching what the renderer draws.
fn char_display_width(ch: char) -> usize {
    ratatui::text::Span::raw(ch.to_string()).width()
}

/// Put a transcript in at the caret, separated by a space from any word
/// directly on either side of it.
fn insert_dictation(field: &mut TextInput, text: &str) {
    let text = text.trim();
    let before = field.as_str()[..field.cursor].chars().next_back();
    let after = field.as_str()[field.cursor..].chars().next();
    let mut piece = String::new();
    if before.is_some_and(|c| !c.is_whitespace()) {
        piece.push(' ');
    }
    piece.push_str(text);
    if after.is_some_and(|c| !c.is_whitespace()) {
        piece.push(' ');
    }
    field.insert_str(&piece);
}

/// Map a byte offset in `text` to the (col, row) of the terminal cell it
/// will render on, using the same char-by-char wrap rule as `wrap_spans`.
///
/// - `prefix_width` is the display width preceding `text` on the first visual
///   row (e.g. the `"  Prompt: "` label). It is consumed only on row 0; after
///   any wrap or `'\n'`, the next visual row starts at column 0.
/// - `wrap_width` is the inner width of the block (border-subtracted). A
///   width of 0 short-circuits to (prefix_width, 0).
/// - `'\n'` in `text` is treated as a hard line break.
///
/// This function and `wrap_spans` MUST stay in lock-step: any change to the
/// wrap rule has to land in both, otherwise the cursor drifts off what was
/// actually drawn. Both use lazy wrap (wrap only when the next char would
/// overflow), so a cursor at end-of-row sits at col=wrap_width on that row
/// — which is still inside the inner area (wrap_width = area.width - 2).
fn wrapped_cursor_pos(
    text: &str,
    cursor_byte: usize,
    prefix_width: usize,
    wrap_width: usize,
) -> (usize, usize) {
    let cursor_byte = cursor_byte.min(text.len());
    let mut col = prefix_width;
    let mut row = 0usize;
    if wrap_width == 0 {
        return (col, row);
    }
    let mut byte = 0usize;
    for ch in text.chars() {
        if byte >= cursor_byte {
            break;
        }
        if ch == '\n' {
            row += 1;
            col = 0;
        } else {
            let w = char_display_width(ch);
            if col + w > wrap_width {
                row += 1;
                col = 0;
            }
            col += w;
        }
        byte += ch.len_utf8();
    }
    (col, row)
}

/// Pre-wrap a sequence of styled spans into visual `Line`s by display width.
///
/// Char-by-char lazy wrap (no word-boundary detection). This makes our layout
/// authoritative: each produced `Line` has display width ≤ `wrap_width`, so
/// `Paragraph::wrap(Wrap { trim: false })` leaves it untouched and the cursor
/// position computed by `wrapped_cursor_pos` lines up exactly with what was
/// drawn — no two-source-of-truth between renderer and cursor.
///
/// Span styles are preserved across wrap points by splitting the span text
/// at the wrap boundary and re-emitting both halves with the same style.
/// `'\n'` inside span content is NOT handled here — callers split on `'\n'`
/// before calling so each invocation wraps a single logical line.
fn wrap_spans(spans: Vec<Span<'static>>, wrap_width: usize) -> Vec<Line<'static>> {
    if wrap_width == 0 || spans.is_empty() {
        return vec![Line::from(spans)];
    }
    let mut visual: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut col = 0usize;
    for span in spans {
        let style = span.style;
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let w = char_display_width(ch);
            if col + w > wrap_width {
                if !chunk.is_empty() {
                    visual
                        .last_mut()
                        .unwrap()
                        .push(Span::styled(std::mem::take(&mut chunk), style));
                }
                visual.push(Vec::new());
                col = 0;
            }
            chunk.push(ch);
            col += w;
        }
        if !chunk.is_empty() {
            visual.last_mut().unwrap().push(Span::styled(chunk, style));
        }
    }
    visual.into_iter().map(Line::from).collect()
}

/// Build styled Text with highlighted file paths
fn build_highlighted_text<'a>(
    text: &str,
    file_paths: &HashSet<String>,
    text_color: Color,
    highlight_color: Color,
) -> Text<'a> {
    let normal_style = Style::default().fg(text_color);
    let highlight_style = Style::default().fg(highlight_color).bold();

    let lines: Vec<Line> = text
        .split('\n')
        .map(|line| {
            let mut spans: Vec<Span> = Vec::new();
            let mut remaining = line;

            while !remaining.is_empty() {
                // Find the earliest file path match in the remaining text
                let mut earliest: Option<(usize, &str)> = None;
                for path in file_paths {
                    if let Some(pos) = remaining.find(path.as_str()) {
                        if earliest.is_none() || pos < earliest.unwrap().0 {
                            earliest = Some((pos, path.as_str()));
                        }
                    }
                }

                if let Some((pos, path)) = earliest {
                    if pos > 0 {
                        spans.push(Span::styled(remaining[..pos].to_string(), normal_style));
                    }
                    spans.push(Span::styled(path.to_string(), highlight_style));
                    remaining = &remaining[pos + path.len()..];
                } else {
                    spans.push(Span::styled(remaining.to_string(), normal_style));
                    break;
                }
            }

            Line::from(spans)
        })
        .collect();

    Text::from(lines)
}

/// Fuzzy find files in a directory (respects .gitignore)
fn fuzzy_find_files(
    project_path: &Path,
    pattern: &str,
    max_results: usize,
    git_ops: &dyn GitOperations,
) -> Vec<String> {
    // Use git ls-files to get tracked files (respects .gitignore)
    let files = git_ops.list_files(project_path);

    if files.is_empty() {
        return vec![];
    }

    if pattern.is_empty() {
        // Show first N files when pattern is empty
        return files.into_iter().take(max_results).collect();
    }

    let pattern_lower = pattern.to_lowercase();
    let mut matches: Vec<(String, i32)> = files
        .into_iter()
        .filter_map(|path| {
            let path_lower = path.to_lowercase();

            // Simple fuzzy matching: check if all pattern chars appear in order
            let score = fuzzy_score(&path_lower, &pattern_lower);
            if score > 0 {
                Some((path, score))
            } else {
                None
            }
        })
        .collect();

    // Sort by score (higher is better)
    matches.sort_by_key(|a| std::cmp::Reverse(a.1));

    matches
        .into_iter()
        .take(max_results)
        .map(|(path, _)| path)
        .collect()
}

/// The shortest query that is matched as an id prefix. Shorter, almost any
/// query would match some id's first characters.
const MIN_ID_PREFIX: usize = 4;

/// How well `query` matches `task`, and which part matched; `None` when
/// nothing does. Higher is better, ranked in tiers:
///
/// 1. an id prefix (at least `MIN_ID_PREFIX` characters) — an id pasted from
///    MCP output or a log names one task exactly;
/// 2. the title, by `fuzzy_score`;
/// 3. a substring of the description. Not fuzzy: a subsequence across a long
///    description matches almost any query.
///
/// An empty query matches every task equally.
fn task_match_score(task: &Task, query: &str) -> Option<(i32, TaskMatchVia)> {
    const ID_TIER: i32 = 2_000_000;
    const TITLE_TIER: i32 = 1_000_000;
    const DESCRIPTION_SCORE: i32 = 1;

    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some((1, TaskMatchVia::Title));
    }
    if query.chars().count() >= MIN_ID_PREFIX && task.id.to_lowercase().starts_with(&query) {
        return Some((ID_TIER, TaskMatchVia::Id));
    }
    let title = fuzzy_score(&task.title.to_lowercase(), &query);
    if title > 0 {
        return Some((TITLE_TIER + title, TaskMatchVia::Title));
    }
    task.description
        .as_deref()
        .filter(|d| d.to_lowercase().contains(&query))
        .map(|_| (DESCRIPTION_SCORE, TaskMatchVia::Description))
}

/// Calculate fuzzy match score (higher is better, 0 means no match)
fn fuzzy_score(haystack: &str, needle: &str) -> i32 {
    if needle.is_empty() {
        return 1;
    }

    let mut score = 0;
    let mut needle_chars = needle.chars().peekable();
    let mut prev_matched = false;
    let mut prev_was_separator = true;

    for c in haystack.chars() {
        let is_separator = c == '/' || c == '_' || c == '-' || c == '.';

        if let Some(&nc) = needle_chars.peek() {
            if c == nc {
                needle_chars.next();
                score += 1;

                // Bonus for matching after separator (start of word)
                if prev_was_separator {
                    score += 5;
                }
                // Bonus for consecutive matches
                if prev_matched {
                    score += 3;
                }
                prev_matched = true;
            } else {
                prev_matched = false;
            }
        }

        prev_was_separator = is_separator;
    }

    // Only return score if all needle chars were found
    if needle_chars.peek().is_none() {
        score
    } else {
        0
    }
}

/// Resolve the task prompt for a given phase transition, using plugin prompt template.
/// Substitutes {task}, {task_id}, and {phase} placeholders. Returns empty if no template is configured.
fn resolve_prompt(
    plugin: &Option<WorkflowPlugin>,
    phase: &str,
    task_content: &str,
    task_id: &str,
    cycle: i32,
) -> String {
    let template = match phase {
        "preresearch" | "research" => plugin
            .as_ref()
            .and_then(|p| p.prompts.research.as_deref())
            .unwrap_or(""),
        "planning" => plugin
            .as_ref()
            .and_then(|p| p.prompts.planning.as_deref())
            .unwrap_or(""),
        "planning_with_research" => plugin
            .as_ref()
            .and_then(|p| p.prompts.planning_with_research.as_deref())
            .unwrap_or(""),
        "running" => plugin
            .as_ref()
            .and_then(|p| p.prompts.running.as_deref())
            .unwrap_or(""),
        "running_with_research_or_planning" => plugin
            .as_ref()
            .and_then(|p| p.prompts.running_with_research_or_planning.as_deref())
            .unwrap_or(""),
        "review" => plugin
            .as_ref()
            .and_then(|p| p.prompts.review.as_deref())
            .unwrap_or(""),
        _ => return task_content.to_string(),
    };

    if template.is_empty() {
        return String::new();
    }

    template
        .replace("{task}", task_content)
        .replace("{task_id}", task_id)
        .replace("{phase}", &cycle.to_string())
}

/// Resolve the skill command to send via send_keys for a given phase.
/// Returns the plugin command transformed for the target agent, or None if no command is configured.
/// `collapse` controls how `{task}` is substituted.
///
/// `true` flattens the task to a single line, which the **typed** send path
/// needs: it delivers the command with `send_keys`, where an embedded newline is
/// a real Enter and would submit the message half-written.
///
/// `false` substitutes it verbatim. The **launch lane** passes the command in
/// argv, where newlines are just bytes, so a task keeps the paragraphs and lists
/// its author wrote — `spec-kit`'s `/speckit.specify {task}` and `openspec`'s
/// `/opsx:propose {task}` are the two bundled plugins this affects.
#[allow(clippy::too_many_arguments)]
fn resolve_skill_command(
    plugin: &Option<WorkflowPlugin>,
    phase: &str,
    agent_name: &str,
    task_content: &str,
    cycle: i32,
    task_id: &str,
    collapse: bool,
) -> Option<String> {
    let p = plugin.as_ref()?;

    // Commands are stored in canonical form (Claude/Gemini syntax) and transformed per agent
    // Commands may contain {task} and {phase} placeholders
    let cmd = match phase {
        "preresearch" => p
            .commands
            .preresearch
            .as_deref()
            .or(p.commands.research.as_deref()),
        "research" => p.commands.research.as_deref(),
        "planning" | "planning_with_research" => p.commands.planning.as_deref(),
        "running" | "running_with_research_or_planning" => p.commands.running.as_deref(),
        "review" => p.commands.review.as_deref(),
        _ => None,
    }?;

    if cmd.is_empty() {
        // Explicit empty command means "no command" (e.g., void plugin)
        return None;
    }

    // When a prior phase was done, strip {task} — agent already has context
    let expanded =
        if phase == "planning_with_research" || phase == "running_with_research_or_planning" {
            cmd.replace("{task}", "").trim().to_string()
        } else {
            let task_text = if collapse {
                task_content
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                task_content.to_string()
            };
            cmd.replace("{task}", &task_text)
        };
    let expanded = expanded.replace("{phase}", &cycle.to_string());
    let expanded = expanded.replace("{task_id}", task_id);
    skills::transform_plugin_command(&expanded, agent_name)
}

/// Spawn a background thread that optionally switches agent, waits for readiness,
/// then sends a skill command and prompt to the tmux pane.
#[allow(clippy::too_many_arguments)]
fn spawn_send_to_agent(
    tmux_ops: Arc<dyn TmuxOperations>,
    agent_registry: Arc<dyn agent::AgentRegistry>,
    task_id: String,
    agent_hooks: bool,
    auto_trust: bool,
    target: String,
    current_agent: String,
    target_agent: String,
    needs_switch: bool,
    skill_cmd: Option<String>,
    // The same command resolved **without** collapsing `{task}`, for the argv
    // path. An agent switch starts a new process, so it takes the message in argv
    // and keeps the task's line structure; only the typed fallback needs the
    // flattened `skill_cmd`. See `resolve_skill_command`.
    skill_cmd_launch: Option<String>,
    prompt: String,
    prompt_trigger: Option<String>,
    task_content: String,
    auto_dismiss: Vec<crate::config::AutoDismiss>,
    worktree_path: Option<String>,
    project_path: std::path::PathBuf,
    plugin: Option<WorkflowPlugin>,
    profile_env: Vec<(String, String)>,
) {
    std::thread::spawn(move || {
        // If the tmux window is gone, recover it with the agent's resume command
        {
            let agent_ops = agent_registry.get(&target_agent);
            ensure_window_or_recover(
                tmux_ops.as_ref(),
                &target,
                agent_ops.as_ref(),
                worktree_path.as_deref(),
                &task_id,
                &profile_env,
            );
        }

        let mut delivered_at_launch = false;
        if needs_switch {
            // Deploy skills for the incoming agent only if its native skill directory
            // doesn't exist yet. This handles the case where a worktree was created
            // with a different agent (e.g. Claude for planning) and a new agent
            // (e.g. OpenCode for review) is switched in later.
            if let Some(ref wt_path) = worktree_path {
                let already_deployed = skills::agent_native_skill_dir(&target_agent)
                    .map(|(base, namespace)| {
                        let dir = if namespace.is_empty() {
                            Path::new(wt_path).join(base)
                        } else {
                            Path::new(wt_path).join(base).join(namespace)
                        };
                        dir.exists()
                    })
                    .unwrap_or(true); // no native path for this agent — nothing to deploy
                if !already_deployed {
                    write_skills_to_worktree(
                        wt_path,
                        &project_path,
                        &plugin,
                        &[&target_agent],
                        agent_hooks,
                    );
                }
            }
            let agent_ops = agent_registry.get(&target_agent);
            // A switch starts a *new process*, so the opening message goes in argv
            // exactly as it does on a first launch — same act, just into an
            // existing window. A same-agent advance below cannot: that process is
            // already running, so there is no argv to fill.
            let launch_text = compose_launch_text(skill_cmd_launch.as_deref(), &prompt);
            delivered_at_launch =
                agent::spec::can_launch_with_prompt(agent_ops.prompt_injection(), &launch_text);
            let new_cmd = agent_ops.build_interactive_command(if delivered_at_launch {
                &launch_text
            } else {
                ""
            });
            switch_agent_in_tmux(tmux_ops.as_ref(), &target, &current_agent, &new_cmd);
            if !delivered_at_launch {
                // The *new* agent is what has to become ready.
                let _ = wait_for_agent_ready(&tmux_ops, &target, Some(&target_agent), auto_trust);
            }
        }
        if !delivered_at_launch {
            let clear_context = plugin
                .as_ref()
                .map(|p| p.clear_context_on_advance)
                .unwrap_or(false);
            send_skill_and_prompt(
                &tmux_ops,
                &target,
                &skill_cmd,
                &prompt,
                &prompt_trigger,
                &task_content,
                &target_agent,
                &auto_dismiss,
                clear_context,
            );
        }
    });
}

/// Attempts and per-attempt budget for [`deliver_message`].
///
/// Worst case is `DELIVERY_ATTEMPTS × (settle + confirm)` = 3 × (10s + 2s) = 36s,
/// because the settle runs *inside* the attempt loop — and the OpenCodePicker
/// path calls this twice, so ~72s. That only happens when the pane never goes
/// quiet and nothing ever lands, i.e. a session that is already broken; every
/// call site is a background thread, so it delays that task's send and nothing
/// else.
const DELIVERY_ATTEMPTS: u32 = 3;
const DELIVERY_CONFIRM_POLLS: u32 = 10; // x 200ms = 2s

/// Pane-settle budget before each attempt: 1s of quiet, given up on after 10s.
const SETTLE_STABLE_POLLS: u32 = 5;
const SETTLE_MAX_POLLS: u32 = 50;

/// Wait for the pane to stop changing, up to [`SETTLE_MAX_POLLS`].
///
/// Returns whether it settled; callers proceed either way, since a pane that
/// never settles (a spinner, a clock) must not block the send forever.
fn wait_for_pane_settled(tmux_ops: &Arc<dyn TmuxOperations>, target: &str) -> bool {
    let mut last = String::new();
    let mut stable = 0u32;
    for _ in 0..SETTLE_MAX_POLLS {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let now = tmux_ops.capture_pane(target).unwrap_or_default();
        if now == last {
            stable += 1;
            if stable >= SETTLE_STABLE_POLLS {
                return true;
            }
        } else {
            stable = 0;
            last = now;
        }
    }
    false
}

/// Put `text` into the agent's composer, resending while nothing lands.
///
/// An agent TUI that has not attached its stdin reader yet silently discards
/// what it is sent, and bracketed paste does not help: the discard happens in
/// the application, not in the pty. `wait_for_agent_ready` narrows that window
/// but cannot close it — it has no signal for an agent that reports its npm
/// wrapper in `pane_current_command` and declares no readiness indicator, so it
/// falls through to a timeout and sends into whatever is there.
///
/// Landing is judged by **the pane changing**, not by finding the text in it: a
/// composer wraps, re-indents and box-draws what it echoes, so any needle longer
/// than a few characters is unreliable. Conversely a resend only happens while
/// the pane is unchanged — the same rule [`dismiss_launch_dialog`] uses, and for
/// the same reason: a redraw means the first one landed, and resending would
/// double the message.
///
/// Returns whether the message was seen to land. Callers submit either way,
/// because a false negative (a pane that happened not to redraw) must not
/// swallow the task.
fn deliver_message(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    text: &str,
    paste: bool,
) -> bool {
    let needle = delivery_needle(text);
    for attempt in 0..DELIVERY_ATTEMPTS {
        // Settle first, for two reasons. A composer that is still rendering the
        // previous turn may not take the message at all — a phase advance fires
        // as soon as the artifact appears, which can be while the agent is still
        // writing its closing lines. And a pane that is changing on its own makes
        // change-detection meaningless, because the change it sees would be the
        // agent's output rather than the echo of what was sent.
        let settled = wait_for_pane_settled(tmux_ops, target);

        // Clear the composer before a *resend* only. A resend happens because
        // nothing was seen to land, but "seen" is not "did not" — if the first
        // send did land and merely rendered late, appending a second copy gives
        // the agent the message twice, concatenated. Ctrl+U is best-effort: an
        // agent that does not map it to kill-line is no worse off than before
        // this guard, and the first send is never preceded by one, so a fresh
        // composer is never touched.
        if attempt > 0 {
            let _ = tmux_ops.send_key(target, "C-u");
            std::thread::sleep(std::time::Duration::from_millis(150));
        }

        let before = tmux_ops.capture_pane(target).unwrap_or_default();
        let _ = if paste {
            tmux_ops.paste_text(target, text)
        } else {
            tmux_ops.send_text(target, text)
        };
        for _ in 0..DELIVERY_CONFIRM_POLLS {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let Ok(now) = tmux_ops.capture_pane(target) else {
                continue;
            };
            // On a pane that went quiet, any change is the echo. On one that
            // never did, a change proves nothing — it is the agent still
            // writing — so the text itself has to be found. Without that
            // distinction a busy pane confirms on its first poll every time,
            // which is precisely the case the settle step exists for.
            let landed = match (settled, needle.as_deref()) {
                (true, _) => now != before,
                (false, Some(n)) => pane_shows(&now, n),
                (false, None) => now != before,
            };
            if landed {
                return true;
            }
        }
    }
    false
}

/// Send skill command and prompt to the agent via tmux.
/// When there is no prompt_trigger, combines skill command + prompt into a single message
/// (separated by a newline). When a prompt_trigger is set, sends them as two separate messages
/// with the prompt sent only after the trigger text appears in the pane.
#[allow(clippy::too_many_arguments)]
fn send_skill_and_prompt(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    skill_cmd: &Option<String>,
    prompt: &str,
    prompt_trigger: &Option<String>,
    task_content: &str,
    agent_name: &str,
    auto_dismiss: &[crate::config::AutoDismiss],
    clear_context: bool,
) {
    // How this agent's composer takes a message. Read once: it decides both the
    // clear-context send below and the skill+prompt send after it.
    let strategy =
        agent::spec(agent_name).map_or(agent::SendStrategy::Generic, |s| s.send_strategy);

    // Opt-in context clear on phase advance. Agents with no known clear command
    // (`clear_context_command: None`, tbd per issue #46) fall through to a normal
    // send unchanged.
    let clear_cmd = agent::spec(agent_name).and_then(|s| s.clear_context_command);
    if let (true, Some(cmd)) = (clear_context, clear_cmd) {
        // An Ink-class composer (`SendStrategy::Combined`) drops a combined
        // text+Enter `send-keys`: the Enter fires before the TUI has rendered the
        // input, so the command is left parked. That is worse than not clearing —
        // the skill+prompt below is then pasted *onto the end* of the parked text
        // and the whole thing submits as one message, so the phase command never
        // resolves. Deliver it the way a message is delivered and confirm it left
        // the composer. Verified against pi 0.84.3, which is why pi is `Combined`.
        if strategy == agent::SendStrategy::Combined {
            deliver_message(tmux_ops, target, cmd, true);
            submit_message(tmux_ops, target, cmd);
        } else {
            let _ = tmux_ops.send_keys(target, cmd);
        }
        // Wait for the agent to clear its buffer and return to idle prompt.
        // Pattern mirrors the stability-poll loops used elsewhere in this
        // function: poll until pane content stabilises (no changes for ~1s),
        // capped at ~5s total.
        let mut last_content = String::new();
        let mut stable_ticks = 0u32;
        for _ in 0..25 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if let Ok(content) = tmux_ops.capture_pane(target) {
                if content != last_content {
                    last_content = content;
                    stable_ticks = 0;
                } else {
                    stable_ticks += 1;
                    if stable_ticks >= 5 {
                        break;
                    }
                }
            }
        }
    }

    // OpenCode command picker handles args differently: when a command has arguments
    // (e.g. `/agtx-plan abc123`), typing the full string and pressing Enter causes the
    // picker to confirm/insert only the command name — stripping the args. Commands
    // without args (e.g. `/agtx-review`) work fine with a single Enter confirm + submit.
    //
    // Fix: send just the command name, wait for picker, Enter to confirm (inserts cmd),
    // then send the args (picker dismissed, input now has just the command), then Enter.
    if strategy == agent::SendStrategy::OpenCodePicker {
        // Build the full message: skill command (if any) + prompt (if any)
        let full_text = if let Some(cmd) = skill_cmd {
            if !prompt.is_empty() {
                format!("{}\n\n{}", cmd, prompt)
            } else {
                cmd.clone()
            }
        } else if !prompt.is_empty() {
            prompt.to_string()
        } else {
            let oneline = task_content
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            oneline
        };

        if !full_text.is_empty() {
            // Check if the first token looks like a slash command (starts with /)
            let first_line = full_text.lines().next().unwrap_or(&full_text);
            if let Some(space_pos) = first_line.find(' ') {
                let cmd_name = &first_line[..space_pos];
                let cmd_args = &first_line[space_pos..]; // includes leading space
                let rest = &full_text[first_line.len()..]; // rest of the message after first line

                if cmd_name.starts_with('/') {
                    // Send just the command name to trigger the picker. Typed,
                    // not pasted — the picker opens on typing — so this is the
                    // step most exposed to a TUI that is not reading stdin yet,
                    // and losing it loses the whole message: the Enter below then
                    // confirms nothing and the args are typed into an empty
                    // composer. `deliver_message` resends while the pane is
                    // unchanged.
                    deliver_message(tmux_ops, target, cmd_name, false);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    // Enter confirms/inserts the command from picker
                    let _ = tmux_ops.send_key(target, "Enter");
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    // Now send the args + any remaining prompt text
                    let remaining = format!("{}{}", cmd_args, rest);
                    deliver_message(tmux_ops, target, &remaining, false);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    let _ = tmux_ops.send_key(target, "Enter");
                    return;
                }
            }

            // No args (or no slash command): one send, confirmed, then Enter.
            deliver_message(tmux_ops, target, &full_text, false);
            std::thread::sleep(std::time::Duration::from_millis(200));
            // Enter to confirm picker (if any), then second Enter to submit
            let _ = tmux_ops.send_key(target, "Enter");
            std::thread::sleep(std::time::Duration::from_millis(400));
            let _ = tmux_ops.send_key(target, "Enter");
        }
        return;
    }

    // Gemini, Codex, cursor & antigravity: always combine skill+prompt into a
    // single message.
    // Gemini: sending separately causes it to execute the skill and queue the
    //   prompt, which gets lost or arrives too late.
    // Codex: skill mentions ($skill-name) are inline references that must be
    //   part of a message — sending just "$skill" standalone does nothing.
    // Antigravity: descends from the Gemini CLI lineage (settings live under
    //   ~/.gemini/), so it is treated as Ink-class and gets the same
    //   wait-for-echo send. Not yet confirmed against a live session.
    if strategy == agent::SendStrategy::Combined {
        let text_to_send = if let Some(cmd) = skill_cmd {
            if !prompt.is_empty() {
                Some(format!("{}\n\n{}", cmd, prompt))
            } else {
                Some(cmd.clone())
            }
        } else if !prompt.is_empty() {
            Some(prompt.to_string())
        } else {
            let oneline = task_content
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !oneline.is_empty() {
                Some(oneline)
            } else {
                None
            }
        };

        if let Some(text) = text_to_send {
            // Bracketed paste rather than typed keystrokes. Two reasons, both of
            // which the echo-poll this replaces was only working around:
            //
            // 1. It is atomic. `send-keys` streams characters into a TUI that may
            //    not have attached its stdin reader yet, which forces a poll of
            //    `capture_pane` for up to 4s to see the text render before daring
            //    to press Enter. A paste arrives as one write wrapped in
            //    \x1b[200~ … \x1b[201~, so there is no window to lose keystrokes
            //    in and nothing to poll for.
            // 2. It keeps newlines as newlines. A skill command and its prompt are
            //    joined by "\n\n", and `send-keys` delivers those as real Enter
            //    presses — an Ink composer submits on the first one and the rest of
            //    the message arrives as a second, truncated turn. Inside a bracketed
            //    paste they are literal text.
            //
            // Atomic is not the same as delivered, though: an agent that has
            // not attached its stdin reader discards the paste whole, which is
            // how every antigravity task reached its composer empty. So the
            // paste goes through `deliver_message`, which resends while the pane
            // is unchanged, and only then is it submitted.
            deliver_message(tmux_ops, target, &text, true);
            std::thread::sleep(std::time::Duration::from_millis(150));
            // How many Enters this takes is not fixed. A message with a prompt
            // after the command submits on the first; a bare command opens the
            // command picker on the paste and needs a second. `submit_message`
            // decides by watching the composer rather than counting keypresses.
            submit_message(tmux_ops, target, &text);
        }
        return;
    }

    match (skill_cmd, prompt_trigger) {
        // Skill + prompt trigger: must send separately, wait for trigger between them
        (Some(cmd), Some(trigger)) => {
            let _ = tmux_ops.send_keys(target, cmd);
            if !prompt.is_empty()
                && wait_for_prompt_trigger(tmux_ops, target, trigger, auto_dismiss)
            {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = tmux_ops.send_keys(target, prompt);
            }
        }
        // Skill + prompt, no trigger: send separately, wait for agent to finish processing
        (Some(cmd), None) => {
            let _ = tmux_ops.send_keys(target, cmd);

            // Verify the command was received: check that pane content changes within
            // ~3s (agent picked it up). If nothing changed, the agent wasn't ready yet —
            // wait 1s and resend once.
            let baseline = tmux_ops.capture_pane(target).unwrap_or_default();
            let mut received = false;
            for _ in 0..15 {
                // up to 3s
                std::thread::sleep(std::time::Duration::from_millis(200));
                if let Ok(content) = tmux_ops.capture_pane(target) {
                    if content != baseline {
                        received = true;
                        break;
                    }
                }
            }
            if !received {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let _ = tmux_ops.send_keys(target, cmd);
            }
            if !prompt.is_empty() {
                // Wait for agent to process the skill command and become idle again.
                // Requires at least 1 content change (agent started processing) before
                // counting stability, to avoid false-positive when the command hasn't
                // been picked up yet.
                let mut last_content = String::new();
                let mut stable_ticks = 0u32;
                let mut change_count = 0u32;
                for _ in 0..75 {
                    // 15s max
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if let Ok(content) = tmux_ops.capture_pane(target) {
                        if content != last_content {
                            change_count += 1;
                            stable_ticks = 0;
                            last_content = content;
                        } else if change_count >= 1 {
                            stable_ticks += 1;
                            if stable_ticks >= 10 {
                                // 2s of no changes after agent responded
                                break;
                            }
                        }
                    }
                }
                let _ = tmux_ops.send_keys(target, prompt);
            }
        }
        // No skill command, just prompt
        (None, _) => {
            if !prompt.is_empty() {
                let _ = tmux_ops.send_keys(target, prompt);
            } else {
                // No command and no prompt (e.g. void plugin): prefill task in input
                let oneline = task_content
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !oneline.is_empty() {
                    // Task-derived text: must not go through key-name lookup.
                    let _ = tmux_ops.send_text(target, &oneline);
                }
            }
        }
    }
}

/// Resolve the prompt trigger text for a given phase.
/// When set, the system polls the tmux pane for this text before sending the prompt.
fn resolve_prompt_trigger(plugin: &Option<WorkflowPlugin>, phase: &str) -> Option<String> {
    plugin
        .as_ref()
        .and_then(|p| match phase {
            "preresearch" | "research" => p.prompt_triggers.research.clone(),
            "planning" | "planning_with_research" => p.prompt_triggers.planning.clone(),
            "running" | "running_with_research_or_planning" => p.prompt_triggers.running.clone(),
            "review" => p.prompt_triggers.review.clone(),
            _ => None,
        })
        .filter(|s| !s.is_empty())
}

/// Wait for a specific text to appear in a tmux pane, then return.
/// Returns true if the trigger was found, false if timed out.
/// Auto-dismiss rules are checked while waiting: when all detect patterns match
/// and the pane is stable for ~2s, the response keystrokes are sent automatically.
fn wait_for_prompt_trigger(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    trigger: &str,
    auto_dismiss: &[crate::config::AutoDismiss],
) -> bool {
    let mut last_content = String::new();
    let mut stable_ticks = 0u32;

    for _ in 0..600 {
        // ~5 minutes (600 * 500ms)
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Ok(content) = tmux_ops.capture_pane(target) {
            if content == last_content {
                stable_ticks += 1;
            } else {
                stable_ticks = 0;
                last_content = content.clone();
            }

            // Auto-dismiss interactive prompts that block the trigger.
            // Requires stability (2s) to ensure the UI is ready for input.
            if stable_ticks >= 4 {
                for rule in auto_dismiss {
                    if rule.detect.iter().all(|p| content.contains(p.as_str())) {
                        tracing::info!(
                            target = target,
                            patterns = ?rule.detect,
                            response = %rule.response,
                            "Auto-dismiss rule triggered"
                        );
                        for key in rule.response.split('\n') {
                            let _ = tmux_ops.send_key(target, key);
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        stable_ticks = 0;
                        last_content.clear();
                        break;
                    }
                }
                if last_content.is_empty() {
                    continue;
                }
            }

            // Trigger as soon as the text is present in the pane.
            if content.contains(trigger) {
                return true;
            }
        }
    }
    false
}

/// Returns true if a stuck-task notification should be sent for this task.
/// Void plugin tasks are fully user-managed and never produce stuck notifications.
fn should_send_stuck_notification(plugin_name: Option<&str>) -> bool {
    plugin_name != Some("void")
}

/// Check if the phase artifact exists for a task in its worktree.
/// Tries both zero-padded (e.g. "01") and non-padded (e.g. "1") {phase} substitution.
fn phase_artifact_exists(
    worktree_path: &str,
    status: TaskStatus,
    plugin: &Option<WorkflowPlugin>,
    cycle: i32,
) -> bool {
    let rel_template = plugin.as_ref().and_then(|p| match status {
        TaskStatus::Planning => p.artifacts.planning.as_deref(),
        TaskStatus::Running => p.artifacts.running.as_deref(),
        TaskStatus::Review => p.artifacts.review.as_deref(),
        _ => None,
    });

    let Some(rel_template) = rel_template else {
        return false;
    };
    artifact_path_exists(worktree_path, rel_template, cycle)
}

/// Check if the research artifact exists for a task.
/// Tries both zero-padded (e.g. "01") and non-padded (e.g. "1") {phase} substitution.
fn research_artifact_exists(
    worktree_path: &str,
    task_id: &str,
    plugin: &Option<WorkflowPlugin>,
) -> bool {
    let Some(template) = plugin
        .as_ref()
        .and_then(|p| p.artifacts.research.as_deref())
    else {
        return false;
    };
    let rel_template = template.replace("{task_id}", task_id);
    // Research is always cycle 1
    artifact_path_exists(worktree_path, &rel_template, 1)
}

/// The research artifact, written since `entered_at` — the readiness half of
/// [`research_artifact_exists`], as [`phase_artifact_fresh`] is for the other
/// phases. A Backlog task's stamp is its creation time, re-stamped when its
/// research is restarted (`Database::stamp_phase_entered`), so a `research.md`
/// left by the previous run does not read as Ready. No stamp, or a `*` template,
/// falls back to existence. Gating callers keep `research_artifact_exists`.
fn research_artifact_fresh(
    worktree_path: &str,
    task_id: &str,
    plugin: &Option<WorkflowPlugin>,
    entered_at: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    let Some(entered_at) = entered_at else {
        return research_artifact_exists(worktree_path, task_id, plugin);
    };
    let Some(template) = plugin
        .as_ref()
        .and_then(|p| p.artifacts.research.as_deref())
    else {
        return false;
    };
    let rel_template = template.replace("{task_id}", task_id);
    if rel_template.contains('*') {
        return artifact_path_exists(worktree_path, &rel_template, 1);
    }
    let entered_at = std::time::SystemTime::from(entered_at);
    // Research is always cycle 1
    ["01", "1"].iter().any(|phase_str| {
        let full = Path::new(worktree_path).join(rel_template.replace("{phase}", phase_str));
        std::fs::metadata(&full)
            .and_then(|m| m.modified())
            .is_ok_and(|mtime| mtime >= entered_at)
    })
}

/// Determine the phase variant name based on whether prior-phase artifacts exist.
/// Returns the base phase name or a `_with_*` variant.
fn determine_phase_variant(
    phase: &str,
    worktree_path: Option<&str>,
    task_id: &str,
    plugin: &Option<WorkflowPlugin>,
    cycle: i32,
) -> &'static str {
    match phase {
        "planning" => {
            let has_research =
                worktree_path.is_some_and(|wt| research_artifact_exists(wt, task_id, plugin));
            if has_research {
                "planning_with_research"
            } else {
                "planning"
            }
        }
        "running" => {
            let has_prior = worktree_path.is_some_and(|wt| {
                research_artifact_exists(wt, task_id, plugin)
                    || phase_artifact_exists(wt, TaskStatus::Planning, plugin, cycle)
            });
            if has_prior {
                "running_with_research_or_planning"
            } else {
                "running"
            }
        }
        _ => {
            // Phases without variants leak the &str — use a known static
            match phase {
                "review" => "review",
                "research" => "research",
                _ => "running",
            }
        }
    }
}

/// Whether the current phase's artifact was written *during* this phase.
///
/// Existence alone is what `phase_artifact_exists` answers, and it is the wrong
/// question after a resume: the previous cycle's `execute.md` is still on disk,
/// so a task sent back to Running would read `ready` the moment it arrived,
/// before doing any work. The artifact counts only if its mtime is at or after `entered_at`.
///
/// `phase_artifact_exists` stays for its other callers, which ask whether a
/// *prior* phase ever produced its artifact — a gating question, where any plan
/// on disk is the right answer.
///
/// Two fallbacks, both to the existence check: `entered_at` is `None` for a
/// task stored before the column existed, and a glob template names a set of
/// files rather than one, so it has no single mtime to compare.
fn phase_artifact_fresh(
    worktree_path: &str,
    status: TaskStatus,
    plugin: &Option<WorkflowPlugin>,
    cycle: i32,
    entered_at: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    let Some(entered_at) = entered_at else {
        return phase_artifact_exists(worktree_path, status, plugin, cycle);
    };
    let rel_template = plugin.as_ref().and_then(|p| match status {
        TaskStatus::Planning => p.artifacts.planning.as_deref(),
        TaskStatus::Running => p.artifacts.running.as_deref(),
        TaskStatus::Review => p.artifacts.review.as_deref(),
        _ => None,
    });
    let Some(rel_template) = rel_template else {
        return false;
    };
    if rel_template.contains('*') {
        return artifact_path_exists(worktree_path, rel_template, cycle);
    }
    let entered_at = std::time::SystemTime::from(entered_at);
    [format!("{:02}", cycle), cycle.to_string()]
        .iter()
        .any(|phase_str| {
            let full = Path::new(worktree_path).join(rel_template.replace("{phase}", phase_str));
            std::fs::metadata(&full)
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| mtime >= entered_at)
        })
}

/// `Ready` only once the agent's turn is over.
///
/// An agent writes its phase artifact mid-turn and keeps going — measured, a
/// reviewer wrote `review.md`, then ran `git status` and printed a summary — so
/// a fresh artifact under a live `working` report is not done yet, and a caller
/// acting on it would resume an agent that has not stopped. `blocked` likewise: the
/// artifact exists but the agent is now waiting on a person.
///
/// No timestamp comparison, deliberately. The status file holds only the latest
/// event, and writing the artifact is itself a tool call whose `PreToolUse` sets
/// `working` before the file exists, so a current `waiting`/`ended` can only have
/// come after the write. Comparing times would be worse than redundant: hook
/// `ts` is whole seconds against a sub-second mtime, and a `Stop` in the same
/// second as the write would read as older and hold the task at `working`.
///
/// It cannot hold a task forever. A turn that ends reports `waiting`; an agent
/// that exits leaves `ended` or a window that is gone; one that falls silent
/// leaves a `working` record `read_status` stops trusting after
/// `HOOK_STALE_SECS`, and `None` falls back to the artifact alone.
fn gate_ready_on_turn(phase: PhaseStatus, hook: Option<hook_status::HookState>) -> PhaseStatus {
    match (phase, hook) {
        (
            PhaseStatus::Ready,
            Some(hook_status::HookState::Working | hook_status::HookState::Blocked),
        ) => PhaseStatus::Working,
        (phase, _) => phase,
    }
}

/// Check if an artifact path exists, trying both zero-padded and non-padded {phase} substitution.
fn artifact_path_exists(worktree_path: &str, rel_template: &str, cycle: i32) -> bool {
    // Try zero-padded first (e.g. "01"), then non-padded (e.g. "1")
    for phase_str in [format!("{:02}", cycle), cycle.to_string()] {
        let rel_path = rel_template.replace("{phase}", &phase_str);
        let full_path = Path::new(worktree_path).join(&rel_path);

        if rel_path.contains('*') {
            if glob_path_exists(&full_path.to_string_lossy()) {
                return true;
            }
        } else if full_path.exists() {
            return true;
        }
    }
    false
}

/// Simple glob matching for paths with `*` wildcards.
/// Supports directory-level wildcards (e.g. "/path/*/plan.md")
/// and file-level wildcards (e.g. "/path/*-PLAN.md").
fn glob_path_exists(pattern: &str) -> bool {
    let Some(star_pos) = pattern.find('*') else {
        return Path::new(pattern).exists();
    };

    // Split at the wildcard: parent_dir / * / remainder
    let parent = &pattern[..star_pos];
    let remainder = &pattern[star_pos + 1..];
    let parent = parent.trim_end_matches('/');

    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };

    // File-level wildcard: * is in the last path component (e.g. "*-CONTEXT.md")
    let is_file_wildcard = !remainder.starts_with('/');

    for entry in entries.flatten() {
        let path = entry.path();
        if is_file_wildcard {
            // Match against filenames: e.g. "*-CONTEXT.md" matches "01-CONTEXT.md"
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(remainder) {
                    return true;
                }
            }
        } else if path.is_dir() {
            let candidate = format!("{}{}", path.display(), remainder);
            if remainder.contains('*') {
                if glob_path_exists(&candidate) {
                    return true;
                }
            } else if Path::new(&candidate).exists() {
                return true;
            }
        }
    }
    false
}

/// The agent `task` runs in `phase`: the phase's own `[agents]` entry, else the
/// task's own agent (`Task::base_agent`), else the configured default.
///
/// The task's agent stands exactly where `default_agent` would, so a per-phase
/// override still wins, and a phase without one returns to the task's pick —
/// not to the global default, and not to whichever override ran last, which is
/// what `Task::agent` holds by then.
fn phase_agent<'a>(config: &'a MergedConfig, task: &'a Task, phase: &str) -> &'a str {
    config
        .explicit_agent_for_phase(phase)
        .or(task.base_agent.as_deref().filter(|a| !a.is_empty()))
        .unwrap_or(&config.default_agent)
}

/// Determine the target agent for a phase and whether a switch is needed.
/// Returns (target_agent_name, needs_switch). See `phase_agent` for the target.
fn needs_agent_switch(config: &MergedConfig, task: &Task, phase: &str) -> (String, bool) {
    let target = phase_agent(config, task, phase);
    // Empty task.agent means agent not yet assigned (SetupResult pending) — no switch needed
    let switch = !task.agent.is_empty() && task.agent != target;
    (target.to_string(), switch)
}

/// Every agent `task` can run on: the one in its window now, plus each phase's.
/// Used to deploy skills for all of them at worktree setup, since a later phase
/// switch finds the worktree already written.
fn collect_phase_agents(config: &MergedConfig, task: &Task) -> Vec<String> {
    let mut agents: Vec<String> = Vec::new();
    if !task.agent.is_empty() {
        agents.push(task.agent.clone());
    }
    for phase in &["research", "planning", "running", "review"] {
        let agent = phase_agent(config, task, phase).to_string();
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    agents
}

/// Known agent binary names as they appear in `pane_current_command`.
/// Used by `is_pane_at_shell` to detect when an agent process is running.
/// Does NOT include `node` — Node/Ink agents (Gemini, Cursor, OpenCode, Codex) are
/// detected via `AGENT_ACTIVE_INDICATORS` instead, so Check 2 in `wait_for_agent_ready`
/// can fire for them rather than Check 1 firing too early.
/// Note: on systems where agents are installed via asdf/nvm, all agents run as `node`
/// and Check 1 never fires — AGENT_ACTIVE_INDICATORS is the only reliable signal there.
static AGENT_COMMANDS: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
    agent::AGENT_SPECS
        .iter()
        .flat_map(|s| s.process_names.iter().copied())
        // Not agent binaries: a pane running a Python entry point (the swebench
        // harness) must not read as "back at the shell".
        .chain(["python3", "python"])
        .collect()
});

/// Strings in pane content that indicate an agent TUI is active and ready.
/// Used by `is_agent_active` to detect agents like Gemini, Cursor and Grok that
/// run inside bash/node and don't change `pane_current_command` to their own name.
/// (Grok is a native binary, but the npm package launches it through a wrapper,
/// so the pane still reports `bash`.)
/// Also used by `wait_for_agent_ready` (Check 2) to detect readiness for these agents.
/// Flattened across all agents deliberately: matching is done against any pane
/// regardless of which agent runs there. Attributing each string to its agent
/// would be strictly more correct — "Ask anything" matching in a Claude pane is a
/// false positive today — but that *changes behaviour*, so it belongs in its own
/// change with its own test rather than riding inside a refactor that is meant to
/// preserve it.
static AGENT_ACTIVE_INDICATORS: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| {
        agent::AGENT_SPECS
            .iter()
            .flat_map(|s| s.active_indicators.iter().copied())
            .collect()
    });

/// Check if the pane is running a shell (i.e. the agent has exited).
/// Returns true when `pane_current_command` reports a shell (bash, zsh, sh, fish)
/// rather than an agent process.
fn is_pane_at_shell(tmux_ops: &dyn TmuxOperations, target: &str) -> bool {
    if let Some(cmd) = tmux_ops.pane_current_command(target) {
        // Compared whole, not by substring. `pane_current_command` reports the
        // command *name*, so equality is what the field means — and a substring
        // test lets short names swallow unrelated processes: `pi` matches `pip`,
        // `pipx`, `pipenv` and `pinentry`, and `agent` (cursor) matches anything
        // ending in it. Every one of those would read as "an agent is running"
        // for *every* task, since this list is flattened across all agents.
        let cmd = cmd.trim();
        !AGENT_COMMANDS.contains(&cmd)
    } else {
        false
    }
}

/// Orchestrator is live iff its tmux window exists (no pane-command peeking).
fn is_orchestrator_live(tmux_ops: &dyn TmuxOperations, target: &str) -> bool {
    tmux_ops.window_exists(target).unwrap_or(false)
}

/// Startup reattach: returns the target if a window survives, replaying catch-up.
fn detect_existing_orchestrator(
    experimental: bool,
    tmux_ops: &dyn TmuxOperations,
    tmux_project_name: &str,
    db: Option<&Database>,
    tasks: &[Task],
    project_path: Option<&Path>,
) -> Option<String> {
    if !experimental {
        return None;
    }
    let target = format!("{}:orchestrator", tmux_project_name);
    if !tmux_ops.window_exists(&target).unwrap_or(false) {
        return None;
    }
    if let Some(db) = db {
        run_orchestrator_catchup(db, tasks, project_path);
    }
    Some(target)
}

/// Kill all windows matching `target` (tmux allows duplicates); false if the 16-iter cap is hit.
fn kill_windows_by_name(tmux_ops: &dyn TmuxOperations, target: &str) -> bool {
    for _ in 0..16 {
        if !tmux_ops.window_exists(target).unwrap_or(false) {
            return true;
        }
        let _ = tmux_ops.kill_window(target);
    }
    !tmux_ops.window_exists(target).unwrap_or(false)
}

/// Replay "completed phase" notifications for tasks whose artifact is on disk.
fn run_orchestrator_catchup(db: &Database, tasks: &[Task], project_path: Option<&Path>) {
    let existing: HashSet<String> = db
        .peek_notifications()
        .unwrap_or_default()
        .into_iter()
        .map(|n| n.message)
        .collect();

    for task in tasks {
        if !matches!(task.status, TaskStatus::Planning | TaskStatus::Running) {
            continue;
        }
        let plugin = match &task.plugin {
            Some(name) => WorkflowPlugin::load(name, project_path).ok(),
            None => skills::load_bundled_plugin("agtx"),
        };
        let Some(ref wt) = task.worktree_path else {
            continue;
        };
        if !phase_artifact_fresh(wt, task.status, &plugin, task.cycle, task.phase_entered_at) {
            continue;
        }
        let short_id = if task.id.len() >= 8 {
            &task.id[..8]
        } else {
            &task.id
        };
        let message = format!(
            "Task \"{}\" ({}) completed phase: {}",
            task.title,
            short_id,
            task.status.as_str()
        );
        if existing.contains(&message) {
            continue;
        }
        let _ = db.create_notification(&crate::db::Notification::for_task(
            crate::db::NotificationKind::PhaseCompleted,
            &task.id,
            message,
        ));
    }
}

/// Check if an agent is actively running in the pane.
/// Uses both `pane_current_command` (works for Claude, Codex, Copilot) and
/// pane content indicators (works for Gemini which runs inside bash).
fn is_agent_active(tmux_ops: &dyn TmuxOperations, target: &str, agent_name: Option<&str>) -> bool {
    // Check 1: agent process visible in pane_current_command
    if !is_pane_at_shell(tmux_ops, target) {
        return true;
    }
    // Check 2: check the bottom of the visible pane for agent UI indicators.
    // Only the last few lines are checked to avoid false positives from
    // indicator strings appearing in conversation output higher up.
    if let Ok(content) = tmux_ops.capture_pane(target) {
        let tail_text = pane_tail(&content, PANE_TAIL_LINES);
        if active_indicators_for(agent_name)
            .iter()
            .any(|s| tail_text.contains(s))
        {
            return true;
        }
    }
    false
}

/// If the tmux window for `target` is gone, recreate it with the agent's resume command.
/// Used before `switch_agent_in_tmux` and `send_skill_and_prompt` to handle dead windows.
fn ensure_window_or_recover(
    tmux_ops: &dyn TmuxOperations,
    target: &str,
    agent_ops: &dyn AgentOperations,
    worktree_path: Option<&str>,
    task_id: &str,
    profile_env: &[(String, String)],
) {
    if !tmux_ops.window_exists(target).unwrap_or(true) {
        let Some(wt_path) = worktree_path else { return };
        if !Path::new(wt_path).exists() {
            return;
        }
        let Some((session, window)) = target.split_once(':') else {
            return;
        };
        if !tmux_ops.has_session(session) {
            let _ = tmux_ops.create_session(session, wt_path);
        }
        let resume_cmd = agent_ops.build_resume_command();
        let _ = tmux_ops.create_window(
            session,
            window,
            wt_path,
            Some(resume_cmd),
            true,
            &agtx_task_env(task_id, wt_path, profile_env),
        );
    }
}

/// Gracefully switch the agent running in a tmux window.
/// Terminates the current agent, waits for the shell prompt,
/// then starts the new agent.
///
/// The exit command comes from `AgentSpec::exit_command`; `None` (codex, cursor)
/// means Ctrl+C is the only way out, and Ctrl+C + Ctrl+D is the last resort when
/// the command does not take. How it is *delivered* is decided by
/// `AgentSpec::send_strategy` — see the comment on the send below.
///
/// Detection uses `tmux display -p #{pane_current_command}` which reports
/// the actual process name (e.g. "claude", "node", "bash"), avoiding
/// false positives from parsing pane text content.
fn switch_agent_in_tmux(
    tmux_ops: &dyn TmuxOperations,
    target: &str,
    current_agent: &str,
    new_agent_cmd: &str,
) {
    // 1. Send the graceful exit command for the current agent.
    // `None` means Ctrl+C is the only way out (codex, cursor). An agent agtx does
    // not know keeps the historical default of /exit.
    let exit_cmd = agent::spec(current_agent).map_or(Some("/exit"), |s| s.exit_command);

    if let Some(cmd) = exit_cmd {
        // An Ink-class composer (`SendStrategy::Combined`) loses a combined
        // text+Enter `send-keys`: Enter fires before the TUI has rendered the
        // input, and the exit command is lost. Send the text, wait for it to
        // echo, then Enter — the same pattern as `send_skill_and_prompt`. Found
        // with gemini; pi's spec records the identical measurement, and
        // antigravity is the same class of TUI. Without this the graceful path is
        // dead code for those agents: the command sits unsent, the 3s poll times
        // out, and every switch away from them kills the agent with Ctrl+C
        // mid-turn — after which the unsent text lands in the bare shell.
        let split_enter = agent::spec(current_agent)
            .is_some_and(|s| s.send_strategy == agent::SendStrategy::Combined);
        if split_enter {
            let _ = tmux_ops.send_text(target, cmd);
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if let Ok(content) = tmux_ops.capture_pane(target) {
                    if content.contains(cmd) {
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = tmux_ops.send_key(target, "Enter");
        } else {
            let _ = tmux_ops.send_keys(target, cmd);
        }
    } else {
        let _ = tmux_ops.send_key(target, "C-c");
    }

    // 2. Poll for agent exit. If the agent was busy, the exit command
    //    may have been queued — so we wait up to 3s for it to take effect.
    //    Uses is_agent_active (checks both pane_current_command AND pane content)
    //    so that Node/Ink agents like Gemini (which always show "bash" as the
    //    process name) are correctly detected as still running.
    let mut found_shell = false;
    for _ in 0..30 {
        // 3s
        std::thread::sleep(std::time::Duration::from_millis(100));
        if !is_agent_active(tmux_ops, target, Some(current_agent)) {
            found_shell = true;
            break;
        }
    }

    // 3. If still running, the agent was likely busy. Ctrl+C to cancel, then retry exit.
    if !found_shell {
        let _ = tmux_ops.send_key(target, "C-c");
        std::thread::sleep(std::time::Duration::from_millis(1000));

        if let Some(cmd) = exit_cmd {
            if current_agent == "gemini" {
                let _ = tmux_ops.send_text(target, cmd);
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if let Ok(content) = tmux_ops.capture_pane(target) {
                        if content.contains(cmd) {
                            break;
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
                let _ = tmux_ops.send_key(target, "Enter");
            } else {
                let _ = tmux_ops.send_keys(target, cmd);
            }
        }

        // Wait for agent exit after retry
        for _ in 0..50 {
            // 5s
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !is_agent_active(tmux_ops, target, Some(current_agent)) {
                found_shell = true;
                break;
            }
        }
    }

    // 4. Last resort: Ctrl+D to force exit
    if !found_shell {
        let _ = tmux_ops.send_key(target, "C-d");
        for _ in 0..20 {
            // 2s
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !is_agent_active(tmux_ops, target, Some(current_agent)) {
                break;
            }
        }
    }

    // 4. Let the shell fully initialize before sending the new agent command
    std::thread::sleep(std::time::Duration::from_millis(2000));

    // 5. Start the new agent
    // Wrap with env -u to clear Claude Code's nesting-detection vars — the
    // persistent shell inherited them at window creation time, so they must
    // be stripped explicitly here (unlike create_window which uses env -u
    // on the initial command only).
    let cmd = format!(
        "env -u CLAUDECODE -u CLAUDE_CODE_ENTRYPOINT {}",
        new_agent_cmd
    );
    // **One layer of quoting here, not two.** `create_window` nests its command
    // inside `sh -c '…'` (`wrap_launch_command`), so a prompt going that way is
    // quoted twice. This path types a command line into the window's
    // *already-running* interactive shell, which parses it once — the quoting
    // `compose_command` already applied is exactly right, and adding
    // `single_quote` again would deliver visible backslashes into the composer.
    if cmd.contains('\n') {
        // A launch-injected prompt keeps its paragraphs, and typing a newline at a
        // shell prompt submits the line. Bracketed paste puts the whole thing in
        // the line editor as literal text, so one Enter runs it intact. If the
        // shell has bracketed paste off this degrades to the typed behaviour —
        // never worse than `send_keys`, which is why the no-newline path is left
        // exactly as it was.
        let _ = tmux_ops.paste_text(target, &cmd);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = tmux_ops.send_key(target, "Enter");
    } else {
        let _ = tmux_ops.send_keys(target, &cmd);
    }

    // 6. Wait for the new agent process to actually start (pane_current_command != shell).
    //    Without this, wait_for_agent_ready may see stale ">" from old pane content
    //    and return before the new agent has even launched.
    //    Includes `node` here so Gemini/Cursor (Node/Ink TUIs) are detected immediately.
    for _ in 0..10 {
        // 10s max
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Some(cmd) = tmux_ops.pane_current_command(target) {
            let process_started =
                AGENT_COMMANDS.iter().any(|a| cmd.contains(a)) || cmd.contains("node");
            if process_started {
                break;
            }
        }
    }
}

/// Wait for an agent in a tmux pane to be ready for input.
/// Handles the bypass warning prompt (sends acceptance) during the wait.
/// Always returns Some — the prompt is always sent (better late than never).
/// Number of consecutive stable polls (1s each) before considering the agent ready.
/// 3s of no pane content changes = agent has finished loading its TUI.
const CONTENT_STABLE_THRESHOLD: u32 = 3;

/// Known first-launch dialogs that block an agent before it accepts any input,
/// paired with the keystroke that answers them.
///
/// A worktree is a brand-new directory every time, and for agents whose trust is
/// per-directory and not inherited (antigravity, cursor) these fire on most task
/// starts — the normal case, not an edge case. Claude is the exception: it
/// honours a trusted ancestor, so with the default in-project `worktree_dir` its
/// trust arm only fires where the worktree has no trusted parent (containers,
/// an out-of-project `worktree_dir`, the smoke runner). See the per-agent notes
/// on `AgentSpec::dialogs`.
/// Every agent's `Launch`-scope dialog, flattened.
///
/// Flat because `wait_for_agent_ready` is handed only a tmux target and does not
/// know which agent runs there. Attributing these at match time is strictly more
/// correct but *changes behaviour*, so it gets its own change. `Session`-scope
/// dialogs are excluded: they are matched against their own agent only, by the
/// refresh loop.
static LAUNCH_DIALOGS: std::sync::LazyLock<Vec<&'static agent::AgentDialog>> =
    std::sync::LazyLock::new(|| {
        agent::AGENT_SPECS
            .iter()
            .flat_map(|s| s.dialogs.iter())
            .filter(|d| d.scope == agent::DialogScope::Launch)
            .collect()
    });

/// The launch dialogs to match in a pane running `agent_name`.
///
/// Attributed when the agent is known, so one agent's prompt is never answered in
/// another's pane — answering sends a menu digit, and a stray "2" typed into a
/// live composer is a real corruption. Falls back to every agent's dialogs for an
/// agent agtx has no spec for, which is the historical behaviour and better than
/// leaving such a pane blocked forever.
fn launch_dialogs_for(agent_name: Option<&str>) -> Vec<&'static agent::AgentDialog> {
    match agent_name.and_then(agent::spec) {
        Some(spec) => spec
            .dialogs
            .iter()
            .filter(|d| d.scope == agent::DialogScope::Launch)
            .collect(),
        None => LAUNCH_DIALOGS.clone(),
    }
}

/// The readiness indicators to look for in a pane running `agent_name`.
///
/// Same reasoning: "Ask anything" in a Claude pane would otherwise read as
/// OpenCode being ready. Unknown agents keep the flat list.
fn active_indicators_for(agent_name: Option<&str>) -> Vec<&'static str> {
    match agent_name.and_then(agent::spec) {
        // `scoped_indicators` are added only here, where the pane's agent is
        // known. They are deliberately absent from AGENT_ACTIVE_INDICATORS: pi's
        // `%/` occurs in ordinary output, so in the flat list it would report an
        // exited claude or codex as still running.
        Some(spec) => spec
            .active_indicators
            .iter()
            .chain(spec.scoped_indicators.iter())
            .copied()
            .collect(),
        None => AGENT_ACTIVE_INDICATORS.clone(),
    }
}

/// The indicators distinctive enough to match anywhere in a pane.
///
/// The counterpart of [`scoped_indicators_for`]: the split exists because the two
/// halves need different match windows. Only [`is_agent_active`] uses the merged
/// list, and it looks at the tail either way.
fn flat_indicators_for(agent_name: Option<&str>) -> Vec<&'static str> {
    match agent_name.and_then(agent::spec) {
        Some(spec) => spec.active_indicators.to_vec(),
        None => AGENT_ACTIVE_INDICATORS.clone(),
    }
}

/// Indicators that are only meaningful at the *bottom* of the pane.
///
/// pi's `%/` is one field of its footer and also occurs in ordinary output
/// (`Coverage: 85%/90%`), so matching it against a whole capture — scrollback
/// included — finds an earlier turn's text rather than a live footer. On the
/// agent-switch path that scrollback belongs to the *previous* agent, so a stale
/// percentage would end the readiness wait before the new agent had execed.
fn scoped_indicators_for(agent_name: Option<&str>) -> &'static [&'static str] {
    agent_name
        .and_then(agent::spec)
        .map_or(&[][..], |spec| spec.scoped_indicators)
}

/// How many lines from the bottom of a capture count as "live now".
const PANE_TAIL_LINES: usize = 5;

/// Per-launch state for [`dismiss_launch_dialog`].
#[derive(Default)]
struct LaunchDialogState {
    /// Answers sent per dialog, and a hash of the pane at the last attempt.
    /// Indexed by position in [`LAUNCH_DIALOGS`], so it grows with the table
    /// rather than needing a hand-maintained size.
    attempts: Vec<(u8, u64)>,
}

/// An agent TUI that has not yet started reading stdin drops the keystrokes, so
/// a single attempt is not enough on a slow machine.
///
/// Sized to span the whole readiness budget (30 polls in step 1 + 30 in the
/// settle loop, one per second), because that is how long the agent has to
/// become ready. An earlier value of 5 exhausted itself in the first five
/// seconds of an emulated swebench container — every answer was dropped, and
/// Claude sat on the bypass warning for the rest of the run. The cap is only a
/// backstop against a pattern that matches something which is not a dialog;
/// the real guard is that a retry requires an unchanged pane.
const LAUNCH_DIALOG_MAX_ATTEMPTS: u8 = 60;

fn hash_of(content: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut h);
    h.finish()
}

/// Answer any `Session`-scope dialog this agent shows, visible in `content`.
///
/// Unlike the launch dialogs these are matched **only** against their own agent,
/// because the caller knows which agent occupies the pane and these prompts can
/// appear at any point in a session rather than once at startup.
fn answer_session_dialogs(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    agent_name: &str,
    content: &str,
) {
    let Some(spec) = agent::spec(agent_name) else {
        return;
    };
    for dialog in spec
        .dialogs
        .iter()
        .filter(|d| d.scope == agent::DialogScope::Session)
    {
        if dialog.matches(content) {
            for key in dialog.answer {
                let _ = tmux_ops.send_key(target, key);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

/// Answer any known first-launch dialog visible in `content`.
///
/// Retries only while **nothing has changed** since the last attempt: an
/// unchanged pane means the keystrokes were dropped, whereas any redraw means
/// they landed and resending would type a stray "2" into the agent's live
/// composer. Capped at [`LAUNCH_DIALOG_MAX_ATTEMPTS`] so a pattern that matches
/// something which is not really a dialog cannot hammer the pane forever.
///
/// Returns true when an answer was sent.
/// The security-decision dialog visible in `content`, if any.
///
/// Detection is deliberately separate from answering: with `auto_trust` off agtx
/// still needs to *know* a trust prompt is up — that is what turns the task card
/// `Blocked` — it just does not answer it.
fn visible_security_dialog(agent_name: Option<&str>, content: &str) -> Option<&'static str> {
    launch_dialogs_for(agent_name)
        .into_iter()
        .find(|d| d.security && d.matches(content))
        .and_then(|d| d.patterns.first().copied())
}

fn dismiss_launch_dialog(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    agent_name: Option<&str>,
    content: &str,
    state: &mut LaunchDialogState,
    auto_trust: bool,
) -> bool {
    let dialogs = launch_dialogs_for(agent_name);
    let content_hash = hash_of(content);
    if state.attempts.len() < dialogs.len() {
        state.attempts.resize(dialogs.len(), (0, 0));
    }
    for (i, dialog) in dialogs.iter().enumerate() {
        if !dialog.matches(content) {
            continue;
        }
        // Vouching for a directory, or accepting unattended tool execution, is the
        // user's call. Left alone the agent simply waits, and the task shows
        // `Blocked` with the reason — nothing is lost, because a prompt handed to
        // the process in argv is queued behind the dialog rather than eaten by it.
        if dialog.security && !auto_trust {
            continue;
        }
        let (attempts, last_hash) = state.attempts[i];
        if attempts >= LAUNCH_DIALOG_MAX_ATTEMPTS {
            continue;
        }
        // The pane redrew since the last answer — it landed; the lingering text
        // is just the previous frame. Do not send into a live composer.
        if attempts > 0 && last_hash != content_hash {
            continue;
        }
        for key in dialog.answer {
            let _ = tmux_ops.send_key(target, key);
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        state.attempts[i] = (attempts + 1, content_hash);
        return true;
    }
    false
}

fn wait_for_agent_ready(
    tmux_ops: &Arc<dyn TmuxOperations>,
    target: &str,
    agent_name: Option<&str>,
    auto_trust: bool,
) -> Option<String> {
    // Step 1: detect the ready signal (up to 30s).
    // Three detection methods, whichever fires first:
    //   1. Agent process detected via pane_current_command (Claude, Codex, Copilot)
    //   2. Known ready indicator in pane content (Gemini's "Type your message")
    //   3. Content stabilization: pane unchanged for 3s after >=3 changes (universal fallback)
    let mut last_content = String::new();
    let mut stable_ticks: u32 = 0;
    let mut change_count: u32 = 0;
    // Shared with the settle loop below so attempt counts carry across both.
    let mut dialog_state = LaunchDialogState::default();

    for _ in 0..30 {
        // 30s (30 * 1s)
        std::thread::sleep(std::time::Duration::from_secs(1));

        // A blocking dialog is checked BEFORE anything that can break out of
        // this loop. A native-binary agent (claude, grok) changes
        // `pane_current_command` to its own name the moment it execs, before it
        // has rendered anything — so Check 1 wins that race and would leave the
        // dialog standing, with the task prompt then typed into the menu.
        let content = tmux_ops.capture_pane(target).ok();
        if let Some(ref c) = content {
            if !auto_trust && visible_security_dialog(agent_name, c).is_some() {
                // Parked awaiting a human. Returning `None` is what stops the
                // caller typing the task into a menu that ignores text — the
                // failure this whole path exists to prevent. Agents on the argv
                // lane never reach here: their prompt is already queued in the
                // process and runs the moment the user answers.
                return None;
            }
            if dismiss_launch_dialog(
                tmux_ops,
                target,
                agent_name,
                c,
                &mut dialog_state,
                auto_trust,
            ) {
                // Keep looping rather than breaking: the answer may have been
                // dropped by a TUI that was not reading stdin yet, and the
                // readiness checks below would otherwise run against a pane
                // that is still showing the dialog.
                last_content = String::new();
                stable_ticks = 0;
                change_count = 0;
                continue;
            }
        }

        // Check 1: agent process detected via pane_current_command
        if !is_pane_at_shell(tmux_ops.as_ref(), target) {
            break;
        }

        // Check 2 & 3: pane content checks
        if let Some(content) = content {
            // Check 2: known ready indicator in pane content. Flat indicators
            // are distinctive enough to match anywhere; `scoped_indicators` are
            // not, so they get the same tail window `is_agent_active` uses —
            // otherwise the previous agent's scrollback answers for the new one.
            let scoped_hit = {
                let tail = pane_tail(&content, PANE_TAIL_LINES);
                scoped_indicators_for(agent_name)
                    .iter()
                    .any(|s| tail.contains(s))
            };
            if scoped_hit
                || flat_indicators_for(agent_name)
                    .iter()
                    .any(|s| content.contains(s))
            {
                break;
            }

            // Check 3: content stabilization (unchanged for 3s)
            // Only count after content has changed multiple times (>=3), so we
            // don't false-positive on shell init output (e.g. asdf notice prints
            // once, then shell pauses while loading profiles/launching agent).
            if content != last_content {
                change_count += 1;
                stable_ticks = 0;
                last_content = content;
            } else if change_count >= 3 {
                stable_ticks += 1;
                if stable_ticks >= CONTENT_STABLE_THRESHOLD {
                    return Some(target.to_string());
                }
            }
        }
    }

    // Step 2: ready signal detected — wait for pane content to stop changing (up to 30s).
    // Needed for Node/Ink agents (Gemini, Cursor) where the process starts before the
    // TUI has finished rendering. Avoids sending the prompt into a half-drawn screen.
    let mut last_content = String::new();
    let mut stable_ticks: u32 = 0;
    for _ in 0..30 {
        // 30s hard timeout
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Ok(content) = tmux_ops.capture_pane(target) {
            // The dialog can render *after* the process is detectable, so it must
            // be watched for here too — this is the case that actually bit in a
            // swebench container: claude exec'd, Check 1 broke out of step 1, and
            // the warning appeared only once we were already in this loop.
            if !auto_trust && visible_security_dialog(agent_name, &content).is_some() {
                return None;
            }
            if dismiss_launch_dialog(
                tmux_ops,
                target,
                agent_name,
                &content,
                &mut dialog_state,
                auto_trust,
            ) {
                last_content = String::new();
                stable_ticks = 0;
                continue;
            }
            if content != last_content {
                stable_ticks = 0;
                last_content = content;
            } else {
                stable_ticks += 1;
                if stable_ticks >= CONTENT_STABLE_THRESHOLD {
                    break;
                }
            }
        }
    }

    // Fixed 2s grace period after stability is detected. There is a small window
    // where the agent's prompt indicator is visible but the input buffer is not
    // yet accepting keystrokes (e.g. Claude finishing async tool registration).
    std::thread::sleep(std::time::Duration::from_secs(2));

    Some(target.to_string())
}

/// Load the workflow plugin for a task, checking agent compatibility.
/// Tries disk first (project-local → global), then falls back to bundled plugins.
fn load_task_plugin(
    task: &Task,
    project_path: Option<&Path>,
    default_agent: &str,
) -> Option<WorkflowPlugin> {
    // An epic always runs the bundled built-in flow, whatever plugin it was
    // stamped with: it needs that flow's research and split skills, and a
    // project plugin with no research phase would otherwise strand it.
    if task.is_epic() {
        return skills::load_bundled_plugin(crate::core::actions::EPIC_PLUGIN);
    }
    let plugin = match &task.plugin {
        Some(name) => WorkflowPlugin::load(name, project_path)
            .ok()
            .or_else(|| skills::load_bundled_plugin(name)),
        None => skills::load_bundled_plugin("agtx"),
    };
    if let Some(ref p) = plugin {
        if !p.supports_agent(default_agent) {
            return None;
        }
    }
    plugin
}

/// Load workflow plugin if configured
fn load_plugin_if_configured(
    config: &MergedConfig,
    project_path: Option<&Path>,
) -> Option<WorkflowPlugin> {
    // For bundled plugins, always write the latest version to disk so updates ship with new releases
    if let (Some(name), Some(pp)) = (config.workflow_plugin.as_ref(), project_path) {
        if let Some((_name, _desc, content)) = skills::BUNDLED_PLUGINS
            .iter()
            .find(|(n, _, _)| *n == name.as_str())
        {
            let plugin_dir = pp.join(".agtx").join("plugins").join(name.as_str());
            let _ = std::fs::create_dir_all(&plugin_dir);
            let _ = std::fs::write(plugin_dir.join("plugin.toml"), content);
        }
    }
    config
        .workflow_plugin
        .as_ref()
        .and_then(|name| WorkflowPlugin::load(name, project_path).ok())
        .or_else(|| skills::load_bundled_plugin("agtx"))
}

/// Home directory for agent-global config that agtx writes as a trust
/// side-effect — today only Codex's `~/.codex/config.toml`.
///
/// `AGTX_AGENT_HOME` overrides `$HOME` so tests can exercise that write without
/// appending temp-dir trust entries to the real user's config, which is
/// otherwise exactly what running the suite does.
fn agent_trust_home() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("AGTX_AGENT_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    std::env::var("HOME").ok().map(PathBuf::from)
}

/// Close a task's old session window so a fresh one can replace it.
///
/// Reaps first, while the pane's descendants can still be attributed to this
/// task — and before the new window exists, since it carries the same
/// AGTX_TASK_ID. Run on the thread that then creates the new window, so the
/// kill finishes before a window of the same name is opened.
fn replace_task_window(task_id: &str, old_target: &str, tmux_ops: &dyn TmuxOperations) {
    if tmux_ops.window_exists(old_target).unwrap_or(false) {
        reap_task_processes(task_id, old_target, tmux_ops);
        let _ = tmux_ops.kill_window(old_target);
    }
}

/// Write skill files to a worktree's .agtx/skills/ directory and agent-native discovery paths.
/// `agent_names` determines which native paths to use (e.g. `.claude/commands/agtx/` for Claude).
/// When multiple agents are configured for different phases, skills are deployed for all of them.
/// The `agtx hook` invocation registered for one agent.
///
/// Task-agnostic: the hook reads AGTX_TASK_ID / AGTX_WORKTREE from the window
/// env. Baking the task id in breaks `skip_worktree`, where every task shares one
/// config file.
///
/// Agents run the command through `sh -c`, so the binary path is shell-quoted
/// when it holds anything but plain path characters. Claude treats a hook's
/// exit 2 as "block", so an unquoted `(` — a syntax error, exit 2 — would drop
/// the user's prompt on `UserPromptSubmit`.
fn hook_command(agtx_bin: &str, agent: &str) -> String {
    format!("{} hook --env {}", shell_word(agtx_bin), agent)
}

/// `s` as one shell word: unchanged when every byte is a plain path character
/// (so existing configs stay byte-identical), else single-quoted.
fn shell_word(s: &str) -> std::borrow::Cow<'_, str> {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._+=:,@%-".contains(&b));
    if plain {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(crate::tmux::single_quote(s))
    }
}

/// The `{Event: [{matcher, hooks: [{type, command}]}]}` shape, which four of the
/// six agents share. Where the object goes and what the events are called still
/// differ — that is `write_hook_config` and [`hook_events`].
fn claude_shaped_hooks(
    agtx_bin: &str,
    agent_name: &str,
    kind: agent::HookConfigKind,
) -> serde_json::Value {
    let base = hook_command(agtx_bin, agent_name);
    let argv_event = agent::spec(agent_name)
        .is_some_and(|s| s.hook_event_source == agent::HookEventSource::Argv);
    let mut out = serde_json::Map::new();
    for (event, matcher) in hook_status::hook_events(kind) {
        let command = if argv_event {
            format!("{} --event {}", base, event)
        } else {
            base.clone()
        };
        let mut group = serde_json::json!({
            "hooks": [{ "type": "command", "command": command }]
        });
        if let (Some(m), Some(obj)) = (matcher, group.as_object_mut()) {
            obj.insert("matcher".to_string(), serde_json::json!(m));
        }
        out.insert((*event).to_string(), serde_json::Value::Array(vec![group]));
    }
    serde_json::Value::Object(out)
}

/// Re-deploy agent configs for worktrees that were set up by a different agtx
/// binary, or for a different board.
///
/// A different board means a repository joined into a workspace (`crate::join`):
/// its worktrees' MCP configs still name the repository's own board, which
/// nothing reads after the join.
///
/// The hook command and every MCP config embed an absolute path from
/// `crate::exe::agtx_binary_path()`. After `cargo install`, a Homebrew upgrade, or a `cargo clean`
/// following a debug-build session, those paths dangle: hooks stop reporting (the
/// board silently falls back to the pane heuristic) and the task's MCP server
/// stops resolving. Neither failure is visible.
///
/// Runs on a background thread at startup and rewrites only worktrees whose
/// marker disagrees with the running binary.
fn refresh_stale_worktree_configs(
    stale_candidates: Vec<(String, Option<String>, Vec<String>)>,
    project_path: PathBuf,
    agent_hooks: bool,
) {
    let current_bin = crate::exe::agtx_binary_path()
        .to_string_lossy()
        .to_string();

    std::thread::spawn(move || {
        let mut plugin_cache: HashMap<Option<String>, Option<WorkflowPlugin>> = HashMap::new();

        for (worktree, plugin_name, agent_names) in stale_candidates {
            let wt = Path::new(&worktree);
            if !wt.exists() {
                continue;
            }
            // A missing marker means the worktree predates the marker itself, so
            // its paths cannot be verified — redeploy to be sure.
            if !worktree_configs_stale(wt, &current_bin, &project_path) {
                continue;
            }
            let plugin = plugin_cache
                .entry(plugin_name.clone())
                .or_insert_with(|| match &plugin_name {
                    Some(name) => WorkflowPlugin::load(name, Some(project_path.as_path()))
                        .ok()
                        .or_else(|| skills::load_bundled_plugin(name)),
                    None => skills::load_bundled_plugin("agtx"),
                })
                .clone();

            tracing::info!(
                worktree = %worktree,
                "Re-deploying agent configs: worktree was set up by a different agtx binary or board"
            );
            let refs: Vec<&str> = agent_names.iter().map(|s| s.as_str()).collect();
            write_skills_to_worktree(&worktree, &project_path, &plugin, &refs, agent_hooks);
        }
    });
}

/// True when a hook command is one agtx wrote, regardless of where the binary
/// lived at the time. See `merge_claude_hooks`.
fn is_agtx_hook_command(command: &str) -> bool {
    command.contains(" hook --env")
}

/// Records which agtx binary deployed a worktree's agent configs, and for which
/// board: the binary path on the first line, the board root on the second.
///
/// Both are baked into the hook command and every MCP config (`mcp-serve
/// <board>`), so moving or reinstalling agtx — or joining the repository into a
/// workspace — silently breaks them for worktrees deployed earlier. This marker
/// makes the mismatch detectable in O(1) per task instead of parsing seven
/// different config formats.
const DEPLOY_MARKER: &str = ".agtx/deployed-by";

fn read_deploy_marker(worktree: &Path) -> Option<String> {
    std::fs::read_to_string(worktree.join(DEPLOY_MARKER))
        .ok()
        .map(|s| s.trim().to_string())
}

fn deploy_marker(agtx_bin: &str, board_root: &Path) -> String {
    format!("{}\n{}", agtx_bin, board_root.display())
}

/// True when the worktree's agent configs were written by another binary or
/// for another board — or the marker is missing or in an older format.
fn worktree_configs_stale(worktree: &Path, agtx_bin: &str, board_root: &Path) -> bool {
    read_deploy_marker(worktree).as_deref() != Some(deploy_marker(agtx_bin, board_root).as_str())
}

/// Compose the opening message handed to an agent at launch: the phase skill
/// command followed by the task prompt.
///
/// Same text `send_skill_and_prompt` builds for the combined-send agents, but
/// given to the process instead of typed at it.
fn compose_launch_text(skill_cmd: Option<&str>, prompt: &str) -> String {
    match (skill_cmd, prompt.trim().is_empty()) {
        (Some(cmd), false) => format!("{}\n\n{}", cmd, prompt),
        (Some(cmd), true) => cmd.to_string(),
        (None, false) => prompt.to_string(),
        (None, true) => String::new(),
    }
}

/// Environment identifying which task a tmux window belongs to.
///
/// Set on the window (tmux `-e`) so the agent — and any hook it spawns —
/// inherits it. Agent hooks are registered once with a task-agnostic command and
/// read these to know what they are reporting about, which is what lets several
/// tasks share one `.claude/settings.local.json` under `skip_worktree`.
fn agtx_task_env(
    task_id: &str,
    worktree: &str,
    profile_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env = vec![
        ("AGTX_TASK_ID".to_string(), task_id.to_string()),
        ("AGTX_WORKTREE".to_string(), worktree.to_string()),
    ];
    env.extend(profile_env.iter().cloned());
    env
}

/// The window environment for the profile a task resolved to (see
/// `App::task_profile`). A profile name that is not defined in the global
/// config yields nothing — the agent's own default home — and a log warning;
/// `undefined_profile_warning` tells the user on the board.
fn profile_env_for(
    config: &MergedConfig,
    task_id: &str,
    profile: Option<&str>,
) -> Vec<(String, String)> {
    match config.named_profile_env(profile) {
        Ok(env) => env,
        Err(name) => {
            tracing::warn!(
                task_id = %task_id,
                profile = %name,
                "Profile is not defined in the global config; launching with the agent's default home"
            );
            Vec::new()
        }
    }
}

/// The board warning for profile names that resolve to nothing: the board's
/// `default_profile`, each workspace repository's (`repo_defaults`), and any
/// profile named by a task that has not finished. `None` when every name in
/// use is defined.
fn undefined_profile_warning(
    config: &MergedConfig,
    repo_defaults: &[String],
    tasks: &[Task],
) -> Option<String> {
    let mut missing: Vec<&str> = config
        .default_profile
        .as_deref()
        .into_iter()
        .chain(repo_defaults.iter().map(String::as_str))
        .chain(
            tasks
                .iter()
                .filter(|t| t.status != TaskStatus::Done)
                .filter_map(|t| t.profile.as_deref()),
        )
        .filter(|name| !name.is_empty() && !config.has_profile(name))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    (!missing.is_empty()).then(|| {
        format!(
            "Undefined agent profile: {} — add [profiles.<name>] to ~/.config/agtx/config.toml",
            missing.join(", ")
        )
    })
}

/// Merge agtx's hook entries into an existing `hooks` object, preserving the
/// user's own entries on the same events.
///
/// agtx's previous entries (identified by the agtx binary path in the command)
/// are dropped first, so re-running against an existing worktree replaces them
/// rather than accumulating duplicates that would fire the hook N times per event.
fn merge_claude_hooks(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    ours: serde_json::Value,
) {
    let mut hooks = settings
        .get("hooks")
        .and_then(|h| h.as_object())
        .cloned()
        .unwrap_or_default();
    merge_hook_events(&mut hooks, ours);
    // Pruning to nothing removes the key rather than leaving `"hooks": {}`, so a
    // worktree with hooks turned off is byte-identical to one that never had them.
    if hooks.is_empty() {
        settings.remove("hooks");
    } else {
        settings.insert("hooks".to_string(), serde_json::Value::Object(hooks));
    }
}

/// True when a handler entry is one agtx wrote, in either shape agents accept:
/// the Claude wrapper `{hooks: [{command}]}` or cursor's flat `{command}`.
///
/// Matched on the invocation, not the binary path — the path changes when agtx is
/// moved or reinstalled, and a prefix match would then stop recognising our own
/// entries, leaving the stale one behind and appending a duplicate.
fn is_agtx_hook_entry(def: &serde_json::Value) -> bool {
    if def["command"].as_str().is_some_and(is_agtx_hook_command) {
        return true;
    }
    def["hooks"].as_array().is_some_and(|hooks| {
        hooks
            .iter()
            .any(|h| h["command"].as_str().is_some_and(is_agtx_hook_command))
    })
}

/// Replace agtx's handlers under each event in `ours`, leaving the user's own
/// entries on those events untouched and every other event alone.
///
/// An event whose `ours` value is an empty array is *pruned*: agtx's handlers are
/// stripped and nothing replaces them, and the key is dropped entirely when
/// nothing else was registered under it. That is what turning `agent_hooks` off
/// uses to unregister from a worktree that already has hooks deployed.
fn merge_hook_events(
    existing: &mut serde_json::Map<String, serde_json::Value>,
    ours: serde_json::Value,
) {
    let Some(ours) = ours.as_object() else {
        return;
    };
    for (event, our_defs) in ours {
        let mut defs: Vec<serde_json::Value> = existing
            .get(event)
            .and_then(|d| d.as_array())
            .map(|a| {
                a.iter()
                    .filter(|d| !is_agtx_hook_entry(d))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if let Some(arr) = our_defs.as_array() {
            defs.extend(arr.iter().cloned());
        }
        if defs.is_empty() {
            existing.remove(event);
        } else {
            existing.insert(event.clone(), serde_json::Value::Array(defs));
        }
    }
}

fn write_skills_to_worktree(
    worktree_path: &str,
    project_path: &Path,
    plugin: &Option<WorkflowPlugin>,
    agent_names: &[&str],
    agent_hooks: bool,
) {
    // Before anything else agtx writes here, so the files below are invisible to
    // git the moment they appear.
    exclude_agtx_files_from_git(Path::new(worktree_path));

    // Replay the project's existing trust onto this worktree, for the one agent
    // that needs it. Antigravity matches trusted paths **exactly** — no ancestor
    // inheritance at any depth — so a user who already trusted the project would
    // otherwise face a fresh prompt for every task.
    //
    // This is the right call site for both paths: worktree creation *and* an agent
    // switch land here, and with a multi-agent config the switched-in agent sees
    // the worktree for the first time at switch time, not at creation.
    //
    // It never grants trust that does not already exist — `seed_from_project` is a
    // no-op unless the project root is in the agent's own store. See
    // `agent::trust`.
    if let Some(home) = agent_trust_home() {
        for agent_name in agent_names {
            if !agent::trust::needs_seeding(agent_name) {
                continue;
            }
            let _ = agent::trust::seed_from_project(
                agent_name,
                project_path,
                Path::new(worktree_path),
                &home,
            );
        }
    }

    let agtx_dir = Path::new(worktree_path).join(".agtx");
    let _ = std::fs::create_dir_all(&agtx_dir);

    // Write canonical .agtx/skills/ directory
    let skills_dir = agtx_dir.join("skills");
    if let Some(ref p) = plugin {
        // Copy skills from plugin directory, falling back to built-in defaults
        if let Some(plugin_dir) = WorkflowPlugin::plugin_dir(&p.name, Some(project_path)) {
            for (skill_name, default_content) in skills::BUILTIN_SKILLS {
                let src = plugin_dir.join(skill_name).join("SKILL.md");
                let dst_dir = skills_dir.join(skill_name);
                let _ = std::fs::create_dir_all(&dst_dir);
                if src.exists() {
                    let _ = std::fs::copy(&src, dst_dir.join("SKILL.md"));
                } else {
                    let _ = std::fs::write(dst_dir.join("SKILL.md"), default_content);
                }
            }
        } else {
            // Plugin dir not found, write defaults
            for (skill_name, skill_content) in skills::BUILTIN_SKILLS {
                let skill_dir = skills_dir.join(skill_name);
                let _ = std::fs::create_dir_all(&skill_dir);
                let _ = std::fs::write(skill_dir.join("SKILL.md"), skill_content);
            }
        }
    } else {
        // Write built-in default skills
        for (skill_name, skill_content) in skills::BUILTIN_SKILLS {
            let skill_dir = skills_dir.join(skill_name);
            let _ = std::fs::create_dir_all(&skill_dir);
            let _ = std::fs::write(skill_dir.join("SKILL.md"), skill_content);
        }
    }

    // Write project-scoped MCP server config for each configured agent.
    // Use the project root path (not the worktree path) so the MCP server opens
    // the correct project DB where tasks are stored.
    let agtx_bin = crate::exe::agtx_binary_path()
        .to_string_lossy()
        .to_string();
    let project_path_str = project_path.to_string_lossy().to_string();
    // Marker for the startup drift check; see DEPLOY_MARKER.
    let _ = std::fs::write(
        Path::new(worktree_path).join(DEPLOY_MARKER),
        deploy_marker(&agtx_bin, project_path),
    );
    for agent_name in agent_names {
        if let Some(spec) = agent::spec(agent_name) {
            write_mcp_config(spec, worktree_path, &project_path_str, &agtx_bin);
            // After the MCP writer, never before: two agents keep their hooks in
            // the same file as their MCP config, and both writers
            // read-modify-write it. Called even when hooks are off, so a worktree
            // deployed with them on gets them removed rather than left firing.
            write_hook_config(spec, worktree_path, &agtx_bin, agent_hooks);
        }
    }
    // Write to agent-native discovery paths (e.g. .claude/commands/agtx/)
    // Deploy for all configured agents so skills are available across phase transitions
    for agent_name in agent_names {
        let Some(spec) = agent::spec(agent_name) else {
            continue;
        };
        if let Some((base_dir, namespace)) = spec.skill_dir {
            let native_dir = if namespace.is_empty() {
                Path::new(worktree_path).join(base_dir)
            } else {
                Path::new(worktree_path).join(base_dir).join(namespace)
            };
            let _ = std::fs::create_dir_all(&native_dir);

            for (skill_dir_name, default_content) in skills::BUILTIN_SKILLS {
                let content =
                    resolve_skill_content(plugin, skill_dir_name, project_path, default_content);
                write_skill_file(spec, skill_dir_name, &content, &native_dir);
            }
        }
    }

    // Last, after every write above (skill files included): a tracked file agtx
    // just rewrote must not read as the agent's work, nor be committed by the
    // phase skills' `git add -A`.
    task_resources::hide_agtx_edits_to_tracked_files(Path::new(worktree_path));
}

/// Write one agent's lifecycle-hook config into its worktree.
///
/// Selected by [`HookConfigKind`](agent::HookConfigKind); `None` means the agent
/// reports nothing and the pane-hash heuristic runs unchanged.
///
/// Every path here is inside the worktree — all six agents accept a project-local
/// hook config, so agtx never writes into `~/.codex`, `~/.gemini` or `~/.cursor`
/// and removing the worktree removes the registration.
///
/// The writers whose file is shared with an MCP config, or may be committed,
/// merge; the rest own their file and are written outright.
fn write_hook_config(spec: &agent::AgentSpec, worktree_path: &str, agtx_bin: &str, enabled: bool) {
    let Some(kind) = spec.hook_config else {
        return;
    };
    let wt = Path::new(worktree_path);
    // When hooks are off this is an *empty* set of handlers under the same event
    // names, which `merge_hook_events` reads as "strip agtx's and add nothing".
    // Skipping the call instead would leave a worktree deployed while hooks were
    // on firing `agtx hook` forever after they were turned off.
    let ours = if enabled {
        claude_shaped_hooks(agtx_bin, spec.name, kind)
    } else {
        empty_hook_events(kind)
    };

    match kind {
        // Shares `.claude/settings.local.json` with the MCP preflight keys
        // `write_mcp_config` just wrote.
        agent::HookConfigKind::ClaudeSettings => {
            merge_hooks_into_json_settings(&wt.join(".claude").join("settings.local.json"), ours);
        }
        // Same shape; `.gemini/settings.json` also carries `mcpServers` and
        // `trust: true`.
        agent::HookConfigKind::GeminiSettings => {
            merge_hooks_into_json_settings(&wt.join(".gemini").join("settings.json"), ours);
        }
        // `.codex/hooks.json` is auto-discovered — no pointer in
        // `.codex/config.toml`, whose `hooks` key is a table, not a path;
        // assigning a string to it makes codex reject the entire config with
        // "invalid type: string, expected struct HooksToml" and lose its MCP
        // server with it. The events sit under a `hooks` object beside an
        // optional `description`. codex-cli 0.144.5.
        agent::HookConfigKind::CodexHooksJson => {
            let dir = wt.join(".codex");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("hooks.json");
            let mut root = read_json_object(&path);
            let mut hooks = root
                .get("hooks")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            merge_hook_events(&mut hooks, ours);
            if hooks.is_empty() {
                root.remove("hooks");
            } else {
                root.entry("description".to_string())
                    .or_insert_with(|| serde_json::json!("agtx phase status"));
                root.insert("hooks".to_string(), serde_json::Value::Object(hooks));
            }
            write_json(&path, &serde_json::Value::Object(root));
        }
        // `{version, hooks: {event: [{command}]}}`. The one agent that does not
        // take the Claude-shaped `{hooks: [{type, command}]}` wrapper — its
        // handlers are a flat list of `{command}`, and written the other way the
        // file parses, loads, and fires nothing. cursor-agent 2026.08.25.
        agent::HookConfigKind::CursorHooksJson => {
            let command = hook_command(agtx_bin, spec.name);
            let mut ours = serde_json::Map::new();
            for (event, _) in hook_status::hook_events(kind) {
                let defs = if enabled {
                    serde_json::json!([{ "command": command }])
                } else {
                    serde_json::json!([])
                };
                ours.insert((*event).to_string(), defs);
            }
            // Merges, like every other writer whose file the project may ship. A
            // worktree is a full checkout, so a repo that tracks
            // `.cursor/hooks.json` has it here — and clobbering it would both
            // destroy the user's hooks and leave a modified tracked file on the
            // task branch for the agent to commit. `.cursor` is not in
            // AGENT_CONFIG_DIRS either, so the diff view would not hide it.
            let dir = wt.join(".cursor");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("hooks.json");
            let mut root = read_json_object(&path);
            let mut hooks = root
                .get("hooks")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            merge_hook_events(&mut hooks, serde_json::Value::Object(ours));
            if hooks.is_empty() {
                root.remove("hooks");
            } else {
                root.insert("version".to_string(), serde_json::json!(1));
                root.insert("hooks".to_string(), serde_json::Value::Object(hooks));
            }
            write_json(&path, &serde_json::Value::Object(root));
        }
        // Grok scans the directory, so agtx owns one file in it and never merges.
        agent::HookConfigKind::GrokHooksJson => {
            let dir = wt.join(".grok").join("hooks");
            let _ = std::fs::create_dir_all(&dir);
            write_json(
                &dir.join("agtx.json"),
                &serde_json::json!({ "hooks": ours }),
            );
        }
        // Keyed by hook *name* first, event second; every handler carries its own
        // `--event` because the payload has no event name. `.agents/` is
        // vendor-neutral and may be committed, so this merges.
        agent::HookConfigKind::AntigravityHooksJson => {
            let dir = wt.join(".agents");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("hooks.json");
            let mut root = read_json_object(&path);
            // Keyed by hook name, so agtx owns one key and pruning is a removal
            // rather than a per-event filter.
            if enabled {
                root.insert(
                    AGTX_HOOK_NAME.to_string(),
                    antigravity_hook_spec(agtx_bin, spec, kind),
                );
            } else {
                root.remove(AGTX_HOOK_NAME);
            }
            write_json(&path, &serde_json::Value::Object(root));
        }
        // opencode auto-discovers `.opencode/plugins/`, so agtx owns one `.ts`
        // file in it and writes or removes it outright — there is no `hooks` key
        // to merge. `ours` (the Claude-shaped JSON computed above) is unused here:
        // this arm speaks TypeScript, not JSON (the same way the antigravity arm
        // ignores it). The plugin reports through `agtx hook --worktree`, because
        // the shared service's env is not the task's.
        agent::HookConfigKind::OpenCodePlugin => {
            let dir = wt.join(".opencode").join("plugins");
            let path = dir.join("agtx-status.ts");
            if enabled {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(&path, opencode_plugin(agtx_bin));
            } else {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
}

/// The same event keys with no handlers, which `merge_hook_events` prunes.
fn empty_hook_events(kind: agent::HookConfigKind) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (event, _) in hook_status::hook_events(kind) {
        out.insert((*event).to_string(), serde_json::json!([]));
    }
    serde_json::Value::Object(out)
}

/// The name agtx registers its hooks under, where the format is keyed by name.
const AGTX_HOOK_NAME: &str = "agtx";

/// Antigravity's per-event handlers, each carrying its own `--event`.
///
/// Its two event shapes are not interchangeable: tool events are grouped under a
/// `matcher`, the rest are a flat list of handlers, and the wrong shape is
/// silently ignored.
fn antigravity_hook_spec(
    agtx_bin: &str,
    spec: &agent::AgentSpec,
    kind: agent::HookConfigKind,
) -> serde_json::Value {
    let handler = |event: &str| {
        let base = hook_command(agtx_bin, spec.name);
        // `--event` only where the agent's payload carries no event name. Read
        // from the spec rather than assumed, so an agent that later needs the
        // same treatment gets it by setting one field.
        let command = match spec.hook_event_source {
            agent::HookEventSource::Argv => format!("{} --event {}", base, event),
            agent::HookEventSource::Payload => base,
        };
        serde_json::json!({ "type": "command", "command": command })
    };
    let mut out = serde_json::Map::new();
    for (event, matcher) in hook_status::hook_events(kind) {
        let entry = match matcher {
            Some(m) => serde_json::json!([{ "matcher": m, "hooks": [handler(event)] }]),
            None => serde_json::json!([handler(event)]),
        };
        out.insert((*event).to_string(), entry);
    }
    serde_json::Value::Object(out)
}

/// The opencode v2 plugin agtx writes. It reports Working on a submitted prompt
/// or an auto-approved permission, Blocked on a permission ask or a `question`
/// tool call, and Waiting when the turn ends (via the `session.execution.*`
/// event stream).
///
/// The event bus is global — it delivers every session in every project — so the
/// plugin resolves its own session id (by `location.directory`) and drops every
/// event that is not its own; otherwise any other agent finishing a turn would
/// flip this card to Ready.
///
/// The default export must be the plain object `{ id, setup }` — that is exactly
/// the shape opencode's plugin-module schema validates (`{ id, setup: function }`),
/// so this does not depend on any named `@opencode/plugin` export existing. It is
/// also fully guarded: a failure here must never break opencode's turn, so every
/// access is optional-chained and every error is swallowed. The absolute `agtx`
/// path is baked in, like every other agent's hook command.
fn opencode_plugin(agtx_bin: &str) -> String {
    const TEMPLATE: &str = r#"import { spawn } from "node:child_process"

const AGTX = __AGTX_BIN__

function report(event, dir) {
  try {
    const c = spawn(AGTX, ["hook", "--worktree", dir, "opencode", "--event", event],
                    { stdio: "ignore", detached: true })
    c.on("error", () => {})
    c.unref()
  } catch {}
}
function sid(e) { return e?.sessionID ?? e?.data?.sessionID ?? e?.durable?.aggregateID ?? null }

export default {
  id: "agtx.status",
  setup(ctx) {
    try {
      const dir = ctx?.location?.directory ?? process.cwd()
      // The event bus is global — it delivers every session in every project — so
      // resolve this session's id (by location.directory) and drop anything else.
      // Without this, any other agent finishing a turn flips this card to Ready.
      let me = null
      // `?.then` (not `.then`) so a missing `list` degrades to "no filtering"
      // instead of throwing and aborting the hook registration below.
      ctx?.session?.list?.()?.then(
        (r) => { me = (r?.data ?? []).find((s) => s?.location?.directory === dir)?.id ?? null },
        () => {}
      )
      const mine = (e) => { const s = sid(e); return !me || !s || s === me }
      // A question tool call that has not yet been answered means the agent is
      // waiting on the user (Blocked). The tool's own auto-allow and the turn
      // ending both fire while it is open and must not clobber that state.
      let questionOpen = false
      ctx?.session?.hook("prompt", (e) => { if (!mine(e)) return; questionOpen = false; report("prompt", dir) })
      ctx?.permission?.hook("evaluate", (e) => {
        if (!mine(e)) return
        if (questionOpen) return
        report(e?.effect === "ask" ? "permission.ask" : "working", dir)
      })
      ctx?.tool?.hook("execute.before", (e) => { if (!mine(e)) return; if (e?.tool === "question") { questionOpen = true; report("permission.ask", dir) } })
      ctx?.tool?.hook("execute.after", (e) => { if (!mine(e)) return; if (e?.tool === "question") { questionOpen = false; report("working", dir) } })
      const ctrl = new AbortController()
      void (async () => {
        try {
          const stream = ctx.event.subscribe({
            types: ["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"],
            signal: ctrl.signal
          })
          for await (const e of stream) {
            if (!me) continue
            if (!mine(e)) continue
            report(questionOpen ? "permission.ask" : "waiting", dir)
          }
        } catch {}
      })()
      return () => ctrl.abort()
    } catch {}
  },
}
"#;
    // A JSON string is a valid JS string literal, so a `"` or `\` in the path
    // cannot break out of it.
    let literal = serde_json::to_string(agtx_bin).unwrap_or_else(|_| "\"agtx\"".to_string());
    TEMPLATE.replace("__AGTX_BIN__", &literal)
}

/// Read a JSON file as an object, or an empty one if it is missing or not an
/// object. Never an error: a config the user can fix is not a reason to refuse to
/// set up their worktree.
fn read_json_object(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_json(path: &Path, value: &serde_json::Value) {
    let _ = std::fs::write(
        path,
        serde_json::to_string_pretty(value).unwrap_or_default(),
    );
}

/// Merge agtx's hooks into a settings file it shares with other keys.
fn merge_hooks_into_json_settings(path: &Path, ours: serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut settings = read_json_object(path);
    merge_claude_hooks(&mut settings, ours);
    write_json(path, &serde_json::Value::Object(settings));
}

/// Insert agtx's entry into a `mcpServers` JSON file without disturbing the rest.
///
/// Shared by the two `…Merge` JSON kinds (antigravity, pi), which differ only in
/// directory and filename: their file is vendor-neutral or written back by the
/// agent's own tooling, so the project's other servers — and any sibling
/// top-level keys — have to survive. A missing or unparseable file starts from an
/// empty object rather than failing, on the same best-effort footing as the rest
/// of worktree setup.
/// Write (or merge) the agtx entry into a JSON config file in the worktree.
/// The shape comes from `agent::mcp::entry_json` — the same source of truth
/// the orchestrator's root registration uses — so the two paths cannot drift
/// apart.
fn write_mcp_entry_json(
    path: &Path,
    kind: agent::McpConfigKind,
    agtx_bin: &str,
    project_path_str: &str,
) {
    let Some((key, entry)) = agent::mcp::entry_json(kind, agtx_bin, project_path_str) else {
        return;
    };
    let mut root = read_json_object(path);
    let mut servers = root
        .get(key)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    servers.insert("agtx".to_string(), entry);
    root.insert(key.to_string(), serde_json::Value::Object(servers));
    write_json(path, &serde_json::Value::Object(root));
}

/// Write (or merge) the agtx `[mcp_servers.agtx]` table into a TOML config file
/// in the worktree, keeping everything else in it — comments included.
///
/// An existing `agtx` table is replaced, so a redeploy after binary drift
/// rewrites a stale path rather than keeping it. A file that does not parse as
/// TOML is left alone if the table text is already in it, and otherwise gets
/// the table appended: the agent reports the bad file either way, and appending
/// keeps the user's bytes.
fn write_mcp_entry_toml(
    path: &Path,
    kind: agent::McpConfigKind,
    agtx_bin: &str,
    project_path_str: &str,
) {
    let Some(table) = agent::mcp::entry_toml(kind, agtx_bin, project_path_str) else {
        return;
    };
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if existing.trim().is_empty() {
        let _ = std::fs::write(path, table);
        return;
    }
    let merged = match (
        existing.parse::<toml_edit::DocumentMut>(),
        table.parse::<toml_edit::DocumentMut>(),
    ) {
        (Ok(mut doc), Ok(entry)) => {
            let Some(ours) = entry
                .get("mcp_servers")
                .and_then(|v| v.get("agtx"))
                .cloned()
            else {
                return;
            };
            if !doc.contains_key("mcp_servers") {
                let mut servers = toml_edit::Table::new();
                servers.set_implicit(true);
                doc.insert("mcp_servers", toml_edit::Item::Table(servers));
            }
            let Some(servers) = doc
                .get_mut("mcp_servers")
                .and_then(|v| v.as_table_like_mut())
            else {
                // `[[mcp_servers]]` or a scalar: no table to put ours under.
                tracing::warn!(path = %path.display(), "mcp_servers is not a table; agtx entry not written");
                return;
            };
            servers.insert("agtx", ours);
            doc.to_string()
        }
        _ if existing.contains("[mcp_servers.agtx]") => return,
        _ => format!("{}\n\n{}", existing.trim_end(), table),
    };
    if merged != existing {
        let _ = std::fs::write(path, merged);
    }
}

/// Write the project-scoped MCP server config for one agent into its worktree.
///
/// Selected by [`McpConfigKind`](agent::McpConfigKind) rather than agent name.
/// The variants are genuinely seven, not one parameterised writer: the formats
/// differ (JSON vs TOML, `mcpServers` vs `mcp_servers` vs `mcp`), two must
/// **merge** rather than overwrite because their file may already be tracked in
/// the repo, and two carry a side-effect beyond the config file itself — so the
/// `…Merge` names mark where clobbering a user's file is the failure mode.
///
/// `project_path_str` is the *project root*, not the worktree, so the server
/// opens the project DB where tasks actually live.
fn write_mcp_config(
    spec: &agent::AgentSpec,
    worktree_path: &str,
    project_path_str: &str,
    agtx_bin: &str,
) {
    let Some(kind) = spec.mcp_config else {
        return;
    };
    match kind {
        agent::McpConfigKind::ClaudeJson => {
            // Merged, not overwritten: a project may track its own `.mcp.json`
            // (other servers, sibling keys), and every worktree is a checkout of
            // it. An existing `agtx` entry is replaced — two would duplicate tools.
            write_mcp_entry_json(
                &Path::new(worktree_path).join(".mcp.json"),
                agent::McpConfigKind::ClaudeJson,
                agtx_bin,
                project_path_str,
            );
            // Merge into any existing settings rather than replacing them:
            // `.claude` is in AGENT_CONFIG_DIRS, so a project that ships its own
            // settings.local.json has it copied into every worktree, and a plain
            // write would silently drop the user's permissions/env/hooks.
            // Same merge-don't-overwrite rule the grok and antigravity writers follow.
            let claude_dir = Path::new(worktree_path).join(".claude");
            let _ = std::fs::create_dir_all(&claude_dir);
            let settings_path = claude_dir.join("settings.local.json");
            let mut settings = std::fs::read_to_string(&settings_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .filter(|v| v.is_object())
                .unwrap_or_else(|| serde_json::json!({}));

            if let Some(obj) = settings.as_object_mut() {
                // Pre-trust the agtx MCP server so Claude doesn't show an interactive
                // trust dialog when the agent window opens for the first time.
                obj.insert(
                    "enableAllProjectMcpServers".to_string(),
                    serde_json::json!(true),
                );
                // agtx always launches Claude with --dangerously-skip-permissions, and
                // since Claude Code ~2.1 that mode is gated behind an interactive
                // "Yes, I accept" dialog. A worktree is a brand-new directory every
                // time, so without this the agent parks on that dialog and the task
                // prompt is typed into the menu. (IS_SANDBOX=1 covers only the
                // separate root-user check, not this one.)
                //
                // Note this is a *settings* key, so unlike `hasTrustDialogAccepted`
                // (a ~/.claude.json project record) a worktree-local file is enough.
                obj.insert(
                    "skipDangerousModePermissionPrompt".to_string(),
                    serde_json::json!(true),
                );
            }
            let _ = std::fs::write(
                &settings_path,
                serde_json::to_string_pretty(&settings).unwrap_or_default(),
            );
        }
        agent::McpConfigKind::CodexToml => {
            // Shared shape with the orchestrator's root registration — which
            // also carries the double-quote escaping this arm was missing.
            // Merged like grok's: a project may track `.codex/config.toml`.
            let dir = Path::new(worktree_path).join(".codex");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_toml(
                &dir.join("config.toml"),
                agent::McpConfigKind::CodexToml,
                agtx_bin,
                project_path_str,
            );

            // No `[projects."<worktree>"] trust_level = "trusted"` entry is
            // written into the user's global ~/.codex/config.toml. Measured
            // against codex 0.144.5: codex resolves trust to the **git
            // repository root** — its own dialog says so, "You're in a
            // subdirectory of a Git project. Trusting will apply to the
            // repository root." With only the root trusted, a worktree beneath
            // it shows no dialog *and* loads its own .codex/config.toml, and
            // `/mcp` lists agtx either way. A per-worktree entry buys nothing
            // and accumulates one line per worktree in the user's config.
            //
            // That leaves the case where the user never trusted the project at
            // all. It is a decision for them, surfaced rather than made here —
            // see `agent_trust`.
        }
        agent::McpConfigKind::GeminiJson => {
            // Merge, don't overwrite. `.gemini` is in AGENT_CONFIG_DIRS, so a
            // project shipping its own settings.json has it copied into every
            // worktree, and a plain write drops the user's theme, model and any
            // `mcpServers` besides agtx. Same rule as the Claude writer above.
            let dir = Path::new(worktree_path).join(".gemini");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_json(
                &dir.join("settings.json"),
                agent::McpConfigKind::GeminiJson,
                agtx_bin,
                project_path_str,
            );
        }
        agent::McpConfigKind::CursorJson => {
            let dir = Path::new(worktree_path).join(".cursor");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_json(
                &dir.join("mcp.json"),
                agent::McpConfigKind::CursorJson,
                agtx_bin,
                project_path_str,
            );
        }
        agent::McpConfigKind::GrokTomlMerge => {
            // Grok reads project-scoped MCP servers from .grok/config.toml (TOML, not JSON),
            // walking from the worktree up to the git root.
            // A repo may already ship a .grok/config.toml — merge the agtx table
            // instead of clobbering the project's own settings.
            let dir = Path::new(worktree_path).join(".grok");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_toml(
                &dir.join("config.toml"),
                agent::McpConfigKind::GrokTomlMerge,
                agtx_bin,
                project_path_str,
            );
        }
        agent::McpConfigKind::AntigravityJsonMerge => {
            // Antigravity reads workspace MCP servers from .agents/mcp_config.json
            // (JSON, `mcpServers`). `.agents/` is vendor-neutral and may already be
            // tracked in the repo, so merge the agtx entry into any existing file
            // instead of clobbering the project's own servers.
            let dir = Path::new(worktree_path).join(".agents");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_json(
                &dir.join("mcp_config.json"),
                agent::McpConfigKind::AntigravityJsonMerge,
                agtx_bin,
                project_path_str,
            );
        }
        agent::McpConfigKind::PiJsonMerge => {
            // pi itself has no MCP client; the `pi-mcp-adapter` package provides
            // one and reads `.pi/mcp.json` as its highest-precedence project
            // layer, in the standard `mcpServers` shape. Merged rather than
            // overwritten because the adapter also persists its own per-server
            // `disabled` flags into this file.
            let dir = Path::new(worktree_path).join(".pi");
            let _ = std::fs::create_dir_all(&dir);
            write_mcp_entry_json(
                &dir.join("mcp.json"),
                agent::McpConfigKind::PiJsonMerge,
                agtx_bin,
                project_path_str,
            );
        }
        agent::McpConfigKind::OpenCode => {
            write_mcp_entry_json(
                &Path::new(worktree_path).join("opencode.json"),
                agent::McpConfigKind::OpenCode,
                agtx_bin,
                project_path_str,
            );
        }
    }
}

/// Write one skill into an agent's native discovery directory, in that agent's
/// layout.
///
/// `native_dir` is the already-created base directory (plus namespace subdir if
/// the agent uses one). Selected by [`SkillLayout`] rather than by agent name, so
/// an agent reusing an existing layout needs no code here.
///
/// This is the single implementation behind both [`deploy_skill`] and
/// [`write_skills_to_worktree`], which each carried their own copy of this branch
/// and had already drifted: the latter treated Claude's format as its `_`
/// fallback, so a future agent with a skill dir but no arm would silently get
/// Claude's `.md` layout from one and nothing from the other.
fn write_skill_file(spec: &agent::AgentSpec, skill_name: &str, content: &str, native_dir: &Path) {
    match spec.skill_layout {
        agent::SkillLayout::CommandFile => {
            let transformed = transform_skill_frontmatter(content);
            let filename = skills::skill_dir_to_filename(skill_name, spec.name);
            let _ = std::fs::write(native_dir.join(&filename), transformed);
        }
        agent::SkillLayout::GeminiToml => {
            let description = skills::extract_description(content)
                .unwrap_or_else(|| format!("agtx {} skill", skill_name));
            let toml_content = skills::skill_to_gemini_toml(&description, content);
            let filename = skills::skill_dir_to_filename(skill_name, spec.name);
            let _ = std::fs::write(native_dir.join(&filename), toml_content);
        }
        agent::SkillLayout::SkillDir => {
            let skill_subdir = native_dir.join(skill_name);
            let _ = std::fs::create_dir_all(&skill_subdir);
            let _ = std::fs::write(skill_subdir.join("SKILL.md"), content);
        }
        agent::SkillLayout::OpenCodeFlat => {
            let oc_content = transform_skill_for_opencode(content);
            let filename = skills::skill_dir_to_filename(skill_name, spec.name);
            let _ = std::fs::write(native_dir.join(&filename), oc_content);
        }
    }
}

/// Deploy a single skill to a target directory for the given agent.
/// Writes both the canonical `.agtx/skills/` copy and the agent-native discovery path.
fn deploy_skill(target_dir: &Path, skill_name: &str, content: &str, agent_name: &str) {
    // Write canonical copy
    let canonical_dir = target_dir.join(".agtx/skills").join(skill_name);
    let _ = std::fs::create_dir_all(&canonical_dir);
    let _ = std::fs::write(canonical_dir.join("SKILL.md"), content);

    // Write to agent-native discovery path
    let Some(spec) = agent::spec(agent_name) else {
        return;
    };
    if let Some((base_dir, namespace)) = spec.skill_dir {
        let native_dir = if namespace.is_empty() {
            target_dir.join(base_dir)
        } else {
            target_dir.join(base_dir).join(namespace)
        };
        let _ = std::fs::create_dir_all(&native_dir);
        write_skill_file(spec, skill_name, content, &native_dir);
    }
}

/// Transform YAML frontmatter `name: agtx-plan` → `name: agtx:plan` for agent commands
fn transform_skill_frontmatter(content: &str) -> String {
    if let Some(start) = content.find("name: agtx-") {
        let after_name = &content[start + 6..]; // after "name: "
        if let Some(newline) = after_name.find('\n') {
            let old_name = after_name[..newline].trim();
            let new_name = skills::skill_name_to_command(old_name);
            return content.replacen(
                &format!("name: {}", old_name),
                &format!("name: {}", new_name),
                1,
            );
        }
    }
    content.to_string()
}

/// Transform skill content for OpenCode: strip frontmatter, keep as .md
/// OpenCode uses flat command files and hyphen-separated names (no colon namespace)
fn transform_skill_for_opencode(content: &str) -> String {
    // OpenCode commands use description frontmatter + prompt body
    let description =
        skills::extract_description(content).unwrap_or_else(|| "agtx skill".to_string());
    let body = skills::strip_frontmatter(content);
    format!("---\ndescription: \"{}\"\n---\n{}", description, body)
}

/// Resolve skill content: check plugin override, then fall back to default
fn resolve_skill_content(
    plugin: &Option<WorkflowPlugin>,
    skill_name: &str,
    project_path: &Path,
    default: &str,
) -> String {
    if let Some(ref p) = plugin {
        if let Some(plugin_dir) = WorkflowPlugin::plugin_dir(&p.name, Some(project_path)) {
            let src = plugin_dir.join(skill_name).join("SKILL.md");
            if src.exists() {
                if let Ok(content) = std::fs::read_to_string(&src) {
                    return content;
                }
            }
        }
    }
    default.to_string()
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;

/// The fields a trust prompt is asking permission for, with their values.
///
/// These are exactly the three `App::new` strips from an untrusted project, and
/// the prompt shows them verbatim: consenting to a script you cannot see is not
/// consent. Order is fixed so the dialog does not reshuffle between launches.
fn dangerous_fields(config: &ProjectConfig) -> Vec<(&'static str, String)> {
    [
        ("init_script", config.init_script.as_ref()),
        ("cleanup_script", config.cleanup_script.as_ref()),
        ("copy_files", config.copy_files.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|v| (name, v.clone())))
    .collect()
}

/// Draw the config editor: sections down the left, the selected section's
/// fields on the right, and the selected field's help line at the bottom.
///
/// The help line is where a setting that only affects *new* worktrees says so,
/// rather than leaving the user to discover that the change looked like it
/// applied and did not.
fn draw_config_editor(
    state: &AppState,
    editor: &super::config_editor::ConfigEditor,
    frame: &mut Frame,
    area: Rect,
) {
    // Size to the content rather than to a percentage of the screen: a fixed
    // 72x78% box left everything huddled in the top-left corner of a mostly
    // empty dialog. Measured across *all* sections so switching tabs does not
    // resize the box under the cursor.
    let popup_area = config_editor_area(editor, area);
    frame.render_widget(Clear, popup_area);

    let selected = hex_to_color(&state.config.theme.color_selected);
    let text_color = hex_to_color(&state.config.theme.color_text);
    let dimmed = hex_to_color(&state.config.theme.color_dimmed);
    let accent = hex_to_color(&state.config.theme.color_accent);
    let desc = hex_to_color(&state.config.theme.color_description);

    let dirty_marker = if editor.dirty { " ●" } else { "" };
    let block = Block::default()
        .title(format!(" Configuration{dirty_marker} "))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // section tabs
            Constraint::Min(3),    // fields
            Constraint::Length(2), // help
            Constraint::Length(1), // footer
        ])
        .split(inner);

    // --- section tabs ---
    let mut tab_spans: Vec<Span<'static>> = vec![Span::raw(" ".to_string())];
    for (i, section) in editor.sections.iter().enumerate() {
        let style = if i == editor.section {
            Style::default().fg(selected).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(dimmed)
        };
        tab_spans.push(Span::styled(section.title.to_string(), style));
        if i + 1 < editor.sections.len() {
            tab_spans.push(Span::styled(
                "  ·  ".to_string(),
                Style::default().fg(dimmed),
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), rows[0]);

    // --- fields ---
    let label_width = editor
        .current_section()
        .fields
        .iter()
        .map(|f| f.label.len())
        .max()
        .unwrap_or(12)
        .max(12);

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, field) in editor.current_section().fields.iter().enumerate() {
        let is_selected = i == editor.field;
        let marker = if is_selected { " > " } else { "   " };
        let label_style = if is_selected {
            Style::default().fg(selected).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(text_color)
        };

        let mut spans = vec![
            Span::styled(marker.to_string(), label_style),
            Span::styled(format!("{:<label_width$}  ", field.label), label_style),
        ];

        let editing_here = is_selected.then_some(editor.editing.as_ref()).flatten();
        match (&field.kind, editing_here) {
            // A text or colour field open for typing shows a caret.
            (_, Some(super::config_editor::EditState::Text(input))) => {
                spans.push(Span::styled(
                    format!("{}▏", input.as_str()),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ));
            }
            (FieldKind::Toggle, _) => {
                let on = editor.value(field.id).as_bool();
                spans.push(Span::styled(
                    if on { "[x] on" } else { "[ ] off" }.to_string(),
                    Style::default().fg(if on { accent } else { dimmed }),
                ));
            }
            (FieldKind::Color, _) => {
                let value = editor.value(field.id);
                let hex = value.as_text().to_string();
                // The swatch is the point: a hex string is not a colour anyone
                // can read off the page.
                spans.push(Span::styled(
                    "███ ".to_string(),
                    Style::default().fg(hex_to_color(&hex)),
                ));
                spans.push(Span::styled(hex, Style::default().fg(text_color)));
            }
            (kind, _) => {
                let value = editor.value(field.id);
                let raw = value.as_text();
                let shown = match kind {
                    FieldKind::Choice(choices) => choices
                        .iter()
                        .find(|c| c.value == raw)
                        .map(|c| c.label.clone())
                        .unwrap_or_else(|| raw.to_string()),
                    _ if raw.is_empty() => "(unset)".to_string(),
                    _ => raw.to_string(),
                };
                let style = if raw.is_empty() {
                    Style::default().fg(dimmed)
                } else {
                    Style::default().fg(text_color)
                };
                spans.push(Span::styled(shown, style));
            }
        }
        lines.push(Line::from(spans));
    }

    // Keep the selected row on screen without a scrollbar's worth of machinery:
    // the field list is short and the cursor moves one row at a time.
    let viewport = rows[1].height as usize;
    let offset = editor.field.saturating_sub(viewport.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).scroll((offset as u16, 0)),
        rows[1],
    );

    // --- help / status ---
    let help = editor
        .current_field()
        .map(|f| f.help.to_string())
        .unwrap_or_default();
    let mut help_lines = vec![Line::from(Span::styled(
        format!(" {help}"),
        Style::default().fg(desc),
    ))];
    if let Some(ref status) = editor.status {
        help_lines.push(Line::from(Span::styled(
            format!(" {status}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(help_lines)), rows[2]);

    // --- footer ---
    let footer = if editor.confirming_discard {
        " Unsaved changes. [y] discard  [s] save  [any] back ".to_string()
    } else if let Some(super::config_editor::EditState::Choice { .. }) = editor.editing {
        " [j/k] choose  [Enter] pick  [Esc] cancel ".to_string()
    } else if editor.editing.is_some() {
        " [Enter] accept  [Esc] cancel ".to_string()
    } else {
        " [h/l] section  [j/k] field  [Enter] edit  [C-s] save  [Esc] close ".to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default().fg(dimmed),
        ))),
        rows[3],
    );

    // --- open choice list, drawn over the form ---
    if let Some(super::config_editor::EditState::Choice { selected: pick }) = editor.editing {
        if let Some(FieldKind::Choice(choices)) = editor.current_field().map(|f| &f.kind) {
            let height = (choices.len() as u16 + 2).min(rows[1].height.max(3));
            // Anchor under the *value* column and one row below the field, so
            // the list reads as a dropdown from the thing it is replacing
            // rather than covering the labels beside it.
            let value_column = 3 + label_width as u16 + 2;
            let row = (editor.field.saturating_sub(offset) as u16).saturating_add(1);
            let list_area = Rect {
                x: rows[1].x + value_column,
                y: rows[1].y + row.min(rows[1].height),
                width: rows[1].width.saturating_sub(value_column + 2).clamp(12, 40),
                height,
            };
            let list_area = if list_area.y + list_area.height > inner.y + inner.height {
                Rect {
                    y: (inner.y + inner.height).saturating_sub(list_area.height),
                    ..list_area
                }
            } else {
                list_area
            };
            frame.render_widget(Clear, list_area);
            let items: Vec<ListItem> = choices
                .iter()
                .enumerate()
                .map(|(i, choice)| {
                    let style = if i == pick {
                        Style::default().bg(selected).fg(Color::Black)
                    } else {
                        Style::default().fg(text_color)
                    };
                    ListItem::new(format!(" {} ", choice.label)).style(style)
                })
                .collect();
            frame.render_widget(
                List::new(items).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(accent)),
                ),
                list_area,
            );
        }
    }
}

/// How wide the value column has to be for one field, in cells.
fn config_field_value_width(
    editor: &super::config_editor::ConfigEditor,
    field: &super::config_editor::Field,
) -> usize {
    use super::config_editor::FieldKind;
    match &field.kind {
        FieldKind::Toggle => "[ ] off".len(),
        // The stored value is a swatch plus the hex it names.
        FieldKind::Color => "███ #ffffff".chars().count(),
        // A choice field must fit its longest label, not just the current one:
        // the value changes as the user picks, and a box that grew mid-edit
        // would be worse than one that was always big enough.
        FieldKind::Choice(choices) => choices
            .iter()
            .map(|c| c.label.chars().count())
            .max()
            .unwrap_or(0),
        FieldKind::Text => editor
            .value(field.id)
            .as_text()
            .chars()
            .count()
            .max("(unset)".len()),
    }
}

/// The config editor's box: as small as its content allows, centred, and
/// clamped to the terminal.
fn config_editor_area(editor: &super::config_editor::ConfigEditor, area: Rect) -> Rect {
    const MARKER: usize = 3; // " > "
    const GAP: usize = 2; // between label and value
    const BORDERS: u16 = 2;
    const CHROME_ROWS: u16 = 1 /* tabs */ + 2 /* help + status */ + 1 /* footer */;

    let mut content_width = 0usize;
    let mut rows = 0usize;
    for section in &editor.sections {
        let label_width = section
            .fields
            .iter()
            .map(|f| f.label.chars().count())
            .max()
            .unwrap_or(12)
            .max(12);
        for field in &section.fields {
            let width = MARKER + label_width + GAP + config_field_value_width(editor, field);
            content_width = content_width.max(width);
            // The help line sits inside the same box, so it is part of how wide
            // the box has to be.
            content_width = content_width.max(field.help.chars().count() + 1);
        }
        rows = rows.max(section.fields.len());
    }

    // The tab strip and the footer are as long as they are, whatever the fields
    // measure.
    let tabs: usize = editor
        .sections
        .iter()
        .map(|s| s.title.chars().count())
        .sum::<usize>()
        + editor.sections.len().saturating_sub(1) * 5
        + 1;
    content_width = content_width.max(tabs);
    content_width = content_width
        .max(" [h/l] section  [j/k] field  [Enter] edit  [C-s] save  [Esc] close ".len());

    let width = (content_width as u16 + BORDERS).min(area.width.saturating_sub(4));
    let height = (rows as u16 + CHROME_ROWS + BORDERS).min(area.height.saturating_sub(2));

    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

/// Draw the `?` overlay: every binding, grouped, scrollable.
///
/// Two columns where the terminal is wide enough, which roughly halves the
/// height — in one column the whole reference is a tall thin strip that has to
/// be scrolled even in a large window. Falls back to one column on a narrow
/// terminal, where two would not fit side by side at all.
/// The `b` overlay: the tree (with the filter line when one is open), or the
/// open file with line numbers. Writes the heights it had room for back into
/// the browser so paging and clamping match what is on screen.
fn draw_file_browser(state: &AppState, browser: &FileBrowser, frame: &mut Frame, area: Rect) {
    let theme = &state.config.theme;
    let border = hex_to_color(&theme.color_popup_border);
    let selected_color = hex_to_color(&theme.color_selected);
    let text_color = hex_to_color(&theme.color_text);
    let accent = hex_to_color(&theme.color_accent);
    let dimmed = hex_to_color(&theme.color_dimmed);

    let popup_area = centered_rect(80, 85, area);
    frame.render_widget(Clear, popup_area);

    let title = match &browser.viewer {
        Some(view) => format!(" {} › {} ", browser.label, view.path),
        None => format!(" Files: {} ", browser.label),
    };
    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default().fg(hex_to_color(&theme.color_popup_header)),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let (body, footer_area) = (chunks[0], chunks[1]);
    let footer_style = Style::default().fg(dimmed);

    if let Some(view) = &browser.viewer {
        let note_rows = u16::from(view.note.is_some());
        let text_area = Rect {
            y: body.y + note_rows,
            height: body.height.saturating_sub(note_rows),
            ..body
        };
        if let Some(note) = &view.note {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    format!("({note})"),
                    Style::default().fg(selected_color),
                )),
                Rect { height: 1, ..body },
            );
        }
        let height = text_area.height as usize;
        browser.view_height.set(height);
        let scroll = view.scroll.min(view.max_scroll(height));
        let gutter = view.lines.len().max(1).to_string().len();
        let lines: Vec<Line> = view
            .lines
            .iter()
            .enumerate()
            .skip(scroll)
            .take(height)
            .map(|(i, line)| {
                Line::from(vec![
                    Span::styled(
                        format!("{:>gutter$} ", i + 1),
                        Style::default().fg(dimmed),
                    ),
                    Span::styled(line.as_str(), Style::default().fg(text_color)),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), text_area);

        let position = if view.lines.is_empty() {
            String::new()
        } else {
            format!(
                "  {}-{}/{}",
                scroll + 1,
                (scroll + height).min(view.lines.len()),
                view.lines.len()
            )
        };
        let footer = format!(
            " [j/k] scroll  [C-d/u] page  [g/G] top/bottom  [h/Esc] back  [q] close{position}"
        );
        frame.render_widget(Paragraph::new(footer).style(footer_style), footer_area);
        return;
    }

    let filter_rows = u16::from(browser.filter.is_some());
    let list_area = Rect {
        y: body.y + filter_rows,
        height: body.height.saturating_sub(filter_rows),
        ..body
    };
    if let Some(filter) = &browser.filter {
        let caret = if filter.typing { "▏" } else { "" };
        let line = Line::from(vec![
            Span::styled("/", Style::default().fg(accent)),
            Span::styled(
                format!("{}{caret}", filter.query),
                Style::default().fg(text_color),
            ),
            Span::styled(
                format!("   {} of {} files", browser.match_count(), browser.file_count()),
                Style::default().fg(dimmed),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), Rect { height: 1, ..body });
    }

    let height = list_area.height as usize;
    browser.list_height.set(height);
    let rows = browser.rows();
    // Scroll only as far as needed to keep the cursor on screen.
    let mut offset = browser.list_offset.get();
    if browser.selected < offset {
        offset = browser.selected;
    } else if height > 0 && browser.selected >= offset + height {
        offset = browser.selected + 1 - height;
    }
    offset = offset.min(rows.len().saturating_sub(height));
    browser.list_offset.set(offset);

    let lines: Vec<Line> = if rows.is_empty() {
        vec![Line::from(Span::styled(
            "  no file matches",
            Style::default().fg(dimmed),
        ))]
    } else {
        rows.iter()
            .enumerate()
            .skip(offset)
            .take(height)
            .map(|(i, row)| {
                let marker = match (row.is_dir, row.expanded) {
                    (true, true) => "▾ ",
                    (true, false) => "▸ ",
                    (false, _) => "  ",
                };
                let name = if row.is_dir {
                    format!("{}/", browser.name(row.node))
                } else {
                    browser.name(row.node).to_string()
                };
                let mut style = Style::default().fg(if row.is_dir { accent } else { text_color });
                if i == browser.selected {
                    style = style.fg(Color::Black).bg(selected_color);
                }
                Line::from(vec![
                    Span::raw("  ".repeat(row.depth)),
                    Span::styled(format!("{marker}{name}"), style),
                ])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines), list_area);

    let footer = if browser.filter.as_ref().is_some_and(|f| f.typing) {
        " type to filter  [↑/↓] move  [Enter] view  [Esc] cancel"
    } else {
        " [j/k] move  [l/h] open/close  [Enter] view  [/] filter  [q] close"
    };
    frame.render_widget(Paragraph::new(footer).style(footer_style), footer_area);
}

fn draw_help(state: &AppState, scroll: usize, frame: &mut Frame, area: Rect) {
    const PADDING: u16 = 2;
    const GUTTER: u16 = 3;

    let column_width = help::content_width() as u16;
    let chrome = 2 + PADDING * 2; // borders + padding
    let two_columns = area.width.saturating_sub(4) >= column_width * 2 + GUTTER + chrome;
    let columns = help::columns(if two_columns { 2 } else { 1 });

    let tallest = columns.iter().map(|c| c.len()).max().unwrap_or(0);
    let inner_width = if two_columns {
        column_width * 2 + GUTTER
    } else {
        column_width
    };
    let width = (inner_width + chrome).min(area.width.saturating_sub(4));
    // +2 borders, +1 footer.
    let height = (tallest as u16 + 3).min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup_area);

    let title_color = hex_to_color(&state.config.theme.color_selected);
    let key_color = hex_to_color(&state.config.theme.color_accent);
    let text_color = hex_to_color(&state.config.theme.color_text);
    let dimmed = hex_to_color(&state.config.theme.color_dimmed);

    let block = Block::default()
        .title(" Keys ")
        .borders(Borders::ALL)
        .padding(Padding::horizontal(PADDING))
        .border_style(Style::default().fg(hex_to_color(&state.config.theme.color_popup_border)));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let body = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    let visible = body.height as usize;
    // Never scroll past the last screenful — an overlay that can be scrolled
    // into empty space looks broken. Paced by the tallest column so the two
    // stay in step.
    let max_scroll = tallest.saturating_sub(visible);
    state.help_max_scroll.set(max_scroll);
    let scroll = scroll.min(max_scroll);

    let areas: Vec<Rect> = if two_columns {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(column_width),
                Constraint::Length(GUTTER),
                Constraint::Min(0),
            ])
            .split(body)
            .to_vec()
    } else {
        vec![body]
    };

    for (index, column) in columns.iter().enumerate() {
        // The gutter is chunk 1, so the second column is chunk 2.
        let Some(target) = areas.get(if index == 0 { 0 } else { 2 }) else {
            continue;
        };
        let lines: Vec<Line<'static>> = column
            .iter()
            .skip(scroll)
            .take(visible)
            .map(|(indent, text)| {
                if !*indent {
                    return Line::from(Span::styled(
                        text.clone(),
                        Style::default()
                            .fg(title_color)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                // The key column is fixed-width in `help::rows`, so splitting on
                // it keeps the two colours aligned without measuring anything.
                let split = text.char_indices().nth(18).map_or(text.len(), |(i, _)| i);
                let (keys, action) = text.split_at(split);
                Line::from(vec![
                    Span::raw("  ".to_string()),
                    Span::styled(keys.to_string(), Style::default().fg(key_color)),
                    Span::styled(action.to_string(), Style::default().fg(text_color)),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(Text::from(lines)), *target);
    }

    let more = if max_scroll > 0 {
        format!("  ({}/{})", scroll + 1, max_scroll + 1)
    } else {
        String::new()
    };
    let hint = if max_scroll > 0 {
        format!("[C-d/u] page  [j/k] line  [Esc] close{more}")
    } else {
        "[Esc] close".to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, Style::default().fg(dimmed)))),
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
    );
}

/// Draw the task wizard./// Draw the task wizard.
///
/// A real `Layout` — breadcrumb, the steps already behind you, the active step,
/// a validation line — rather than one flat `Paragraph` of pre-wrapped lines.
/// The old shape meant the plugin list scrolled by hand (bottom-anchored, no
/// scrollbar) and the prompt ran edge to edge with no frame around it.
fn draw_wizard(
    state: &AppState,
    wizard: &super::wizard::WizardState,
    frame: &mut Frame,
    area: Rect,
) {
    frame.render_widget(Clear, area);

    let selected = hex_to_color(&state.config.theme.color_selected);
    let text_color = hex_to_color(&state.config.theme.color_text);
    let dimmed = hex_to_color(&state.config.theme.color_dimmed);
    let accent = hex_to_color(&state.config.theme.color_accent);

    let block = Block::default()
        .title(if wizard.is_editing() {
            " Edit Task "
        } else {
            " New Task "
        })
        .borders(Borders::ALL)
        .padding(Padding::horizontal(WIZARD_PADDING))
        .border_style(Style::default().fg(selected));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Rows behind the cursor are read-only context; the prompt is never one of
    // them, so it is excluded rather than special-cased below.
    let steps = wizard.steps();
    let index = wizard.step_index();
    let context: Vec<(&str, String)> = steps
        .iter()
        .take(index)
        .filter_map(|step| match step {
            WizardStep::Title => Some(("Title", wizard.title.as_str().to_string())),
            WizardStep::Epic => Some(("Epic", wizard.epic_label().to_string())),
            WizardStep::Repo => Some(("Repo", wizard.repo_label().to_string())),
            WizardStep::Agent => Some((
                "Agent",
                wizard.agent_name().unwrap_or("default").to_string(),
            )),
            WizardStep::Profile => Some(("Profile", wizard.profile_label().to_string())),
            WizardStep::Plugin => Some(("Plugin", wizard.plugin_label().to_string())),
            WizardStep::Prompt => None,
        })
        .collect();

    // A title is one line; a prompt and a list want the room. The trailing
    // slack is what stops a short body stretching to fill the popup.
    let title_step = wizard.step() == WizardStep::Title;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                    // breadcrumb
            Constraint::Length(1),                    // rule
            Constraint::Length(context.len() as u16), // completed steps
            Constraint::Length(if context.is_empty() { 0 } else { 1 }),
            // A title is one line; a prompt and a list take the rest.
            if title_step {
                Constraint::Length(3)
            } else {
                Constraint::Min(3)
            },
            // The validation row exists only while there is something in it.
            Constraint::Length(u16::from(wizard.validation.is_some())),
            // Slack, so a fixed-height body does not stretch to fill. A body
            // that already fills needs none, and a second `Min` here would take
            // space from it.
            if title_step {
                Constraint::Min(0)
            } else {
                Constraint::Length(0)
            },
        ])
        .split(inner);

    // --- breadcrumb ---
    let mut crumbs: Vec<Span<'static>> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let style = if i == index {
            Style::default().fg(selected).add_modifier(Modifier::BOLD)
        } else if i < index {
            Style::default().fg(accent)
        } else {
            Style::default().fg(dimmed)
        };
        crumbs.push(Span::styled(step.label().to_string(), style));
        if i + 1 < steps.len() {
            crumbs.push(Span::styled(
                "  ›  ".to_string(),
                Style::default().fg(dimmed),
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(crumbs)), rows[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(rows[1].width as usize),
            Style::default().fg(dimmed),
        ))),
        rows[1],
    );

    // --- completed steps ---
    let context_lines: Vec<Line<'static>> = context
        .into_iter()
        .map(|(label, value)| {
            Line::from(vec![
                Span::styled(format!("{label}: "), Style::default().fg(dimmed)),
                Span::styled(value, Style::default().fg(text_color)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(Text::from(context_lines)), rows[2]);

    // --- the active step ---
    let body = rows[4];
    match wizard.step() {
        WizardStep::Title => draw_wizard_text_field(
            &voice_field_title("Title", WizardStep::Title, state),
            &wizard.title,
            state,
            frame,
            body,
            "What should this task be called?",
            &HashSet::new(),
        ),
        WizardStep::Prompt => draw_wizard_text_field(
            &voice_field_title("Prompt", WizardStep::Prompt, state),
            &wizard.prompt,
            state,
            frame,
            body,
            "# files   / skills   ! tasks",
            &wizard.highlighted_references,
        ),
        WizardStep::Epic
        | WizardStep::Repo
        | WizardStep::Agent
        | WizardStep::Profile
        | WizardStep::Plugin => {
            if let Some(list) = wizard.current_list() {
                draw_wizard_list(wizard.step().label(), list, state, frame, body);
            }
        }
    }

    // --- validation ---
    //
    // Drawn inside the wizard rather than in the footer because the footer is
    // also the background-warning channel, and an unrelated warning must not be
    // able to replace this while the user is reading it.
    if let Some(ref message) = wizard.validation {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(Color::Yellow),
            ))),
            rows[5],
        );
    }
}

/// A text field's border title, carrying the dictation state when dictation is
/// on. Static labels: nothing on the board animates.
fn voice_field_title(label: &str, step: WizardStep, state: &AppState) -> String {
    if !state.config.voice.enabled {
        return label.to_string();
    }
    match &state.voice {
        Some(session) if session.field == step => match (&session.phase, session.held) {
            (VoicePhase::Recording(_), true) => {
                format!("{label} · ● REC — release Space to stop, Esc cancels")
            }
            (VoicePhase::Recording(_), false) => {
                format!("{label} · ● REC — C-r to stop, Esc cancels")
            }
            (VoicePhase::Transcribing(_), _) => format!("{label} · transcribing…"),
        },
        _ => format!("{label} · hold Space to dictate"),
    }
}

/// A bordered text area with the caret anchored in it.
///
/// The caret is a real terminal cursor rather than a drawn block so the OS can
/// render IME composition (Korean, Japanese, Chinese) inline where the text
/// will land.
fn draw_wizard_text_field(
    title: &str,
    input: &TextInput,
    state: &AppState,
    frame: &mut Frame,
    area: Rect,
    hint: &str,
    highlights: &HashSet<String>,
) {
    let text_color = hex_to_color(&state.config.theme.color_text);
    let accent = hex_to_color(&state.config.theme.color_accent);
    let dimmed = hex_to_color(&state.config.theme.color_dimmed);

    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .padding(Padding::horizontal(1))
        .border_style(Style::default().fg(accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if input.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint.to_string(),
                Style::default().fg(dimmed),
            ))),
            inner,
        );
    } else {
        let wrap_width = inner.width as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        for part in input.as_str().split('\n') {
            let spans: Vec<Span<'static>> = if highlights.is_empty() {
                vec![Span::styled(
                    part.to_string(),
                    Style::default().fg(text_color),
                )]
            } else {
                build_highlighted_text(part, highlights, text_color, accent)
                    .lines
                    .into_iter()
                    .flat_map(|l| l.spans)
                    .map(|s| Span::styled(s.content.into_owned(), s.style))
                    .collect()
            };
            lines.extend(wrap_spans(spans, wrap_width));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), inner);
    }

    // No prefix any more: the field's own border is the label, so the caret
    // starts at column 0 of the inner area.
    let (col, row) = wrapped_cursor_pos(input.as_str(), input.cursor, 0, inner.width as usize);
    let x = inner.x.saturating_add(col as u16);
    let y = inner.y.saturating_add(row as u16);
    if x < inner.x + inner.width && y < inner.y + inner.height {
        frame.set_cursor_position((x, y));
    }
}

/// A pick-one list with a scrollbar and, when filtering, the pattern in its
/// border.
///
/// Ratatui's own `List` does the scrolling, so the selection stays in view and
/// the scrollbar shows how much more there is.
fn draw_wizard_list(
    title: &str,
    list: &super::wizard::ListPick,
    state: &AppState,
    frame: &mut Frame,
    area: Rect,
) {
    let selected = hex_to_color(&state.config.theme.color_selected);
    let text_color = hex_to_color(&state.config.theme.color_text);
    let dimmed = hex_to_color(&state.config.theme.color_description);
    let accent = hex_to_color(&state.config.theme.color_accent);

    let block_title = match list.filter.as_ref() {
        Some(filter) => format!(" {title}  /{}▏", filter.as_str()),
        None => format!(" {title} "),
    };
    let block = Block::default()
        .title(block_title)
        .borders(Borders::ALL)
        .padding(Padding::horizontal(1))
        .border_style(Style::default().fg(accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible = list.matching();
    if visible.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Nothing matches that.".to_string(),
                Style::default().fg(dimmed),
            ))),
            inner,
        );
        return;
    }

    let items: Vec<ListItem> = visible
        .iter()
        .map(|i| {
            let option = &list.options[*i];
            let is_selected = *i == list.selected;
            let name_style = if is_selected {
                Style::default().fg(selected).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(text_color)
            };
            let mut spans = vec![
                Span::styled(
                    if is_selected { "› " } else { "  " }.to_string(),
                    name_style,
                ),
                Span::styled(
                    format!("{:<14}", truncate_str(&option.label, 14)),
                    name_style,
                ),
            ];
            if option.active {
                spans.push(Span::styled(
                    "✓ ".to_string(),
                    Style::default().fg(Color::Green),
                ));
            } else {
                spans.push(Span::raw("  ".to_string()));
            }
            spans.push(Span::styled(
                option.description.clone(),
                Style::default().fg(dimmed),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut list_state = ListState::default().with_selected(Some(list.position()));
    frame.render_stateful_widget(List::new(items), inner, &mut list_state);

    if visible.len() > inner.height as usize {
        let mut scrollbar_state = ScrollbarState::new(visible.len()).position(list.position());
        // Inset to the rows the list actually occupies. Handed the whole `area`
        // the track starts on the block's top border and eats its corners.
        let track = Rect {
            y: area.y + 1,
            height: area.height.saturating_sub(2),
            ..area
        };
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .style(Style::default().fg(dimmed)),
            track,
            &mut scrollbar_state,
        );
    }
}

/// A QR module grid as ratatui lines.
///
/// `▀` splits each cell into an upper and a lower module, coloured
/// independently, so the code is square in a terminal whose cells are about
/// twice as tall as they are wide — and half as tall as one module per cell.
///
/// The colours are set explicitly, not left to the theme: a QR must be
/// dark-on-light to scan, and most terminals running agtx are the other way
/// round.
fn qr_lines(total: usize, dark: &[bool]) -> Vec<Line<'static>> {
    let at = |x: usize, y: usize| -> bool { y < total && dark[y * total + x] };
    (0..total)
        .step_by(2)
        .map(|row| {
            let spans: Vec<Span> = (0..total)
                .map(|x| {
                    let upper = at(x, row);
                    let lower = at(x, row + 1);
                    Span::styled(
                        "▀",
                        Style::default()
                            .fg(if upper { Color::Black } else { Color::White })
                            .bg(if lower { Color::Black } else { Color::White }),
                    )
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// Narrowest the `W` overlay may be.
///
/// Wide enough for its longest sentence: the body is drawn unwrapped, because
/// wrapping would break the QR's rows, so a narrower box truncates text rather
/// than reflowing it.
const MOBILE_POPUP_MIN_WIDTH: u16 = 64;
