use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerInfo},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::{Deserialize, Serialize};

use super::board_watch::{BoardView, TaskMark};
use crate::agent::hook_status::{AgentHookStatus, HookState};
use crate::config::{GlobalConfig, ProjectConfig};
use crate::core::actions::CallerKind;
use crate::db::{Database, Task, TaskKind, TaskStatus, TransitionRequest};

/// Whether the MCP server is bound to a specific project or serves all projects globally.
#[derive(Debug, Clone)]
pub enum ServerMode {
    /// Serve a single project (legacy / orchestrator mode — path is fixed at startup).
    Project(PathBuf),
    /// Serve all projects indexed in the global DB.
    /// CRUD tools require a `project_id` parameter.
    Global,
}

// === Parameter types ===

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListProjectsParams {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetConfigParams {
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListTasksParams {
    /// Filter by status: "backlog", "planning", "running", "review", "done". Omit for all tasks.
    #[schemars(description = "Filter by status: backlog, planning, running, review, done")]
    pub status: Option<String>,
    /// Include each task's description. Off by default: a description is most
    /// of a listing's bytes and a polling caller wrote them itself.
    #[schemars(
        description = "Include each task's full description (default false). get_task always includes it."
    )]
    pub include_description: Option<bool>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WaitForBoardChangeParams {
    /// How long to wait for something to need you before answering anyway.
    #[schemars(
        description = "Seconds to wait before answering anyway (default 300, max 900). A timeout is not an error: it means nothing needed you."
    )]
    pub timeout_secs: Option<u64>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetTaskParams {
    /// The task ID (UUID)
    #[schemars(description = "The task ID (UUID)")]
    pub task_id: String,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MoveTaskParams {
    /// The task ID (UUID)
    #[schemars(description = "The task ID (UUID)")]
    pub task_id: String,
    /// Action: "research", "move_forward", "move_to_planning", "move_to_running", "move_to_review", "move_to_done", "resume", "escalate_to_user"
    #[schemars(
        description = "Action: research (start research for backlog task; on one that already has a session, close it and restart research in the same worktree), move_forward, move_to_planning, move_to_running, move_to_review, move_to_done, resume, escalate_to_user"
    )]
    pub action: String,
    /// Optional reason (used with escalate_to_user action)
    #[schemars(description = "Optional reason, used with escalate_to_user action")]
    pub reason: Option<String>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetTransitionStatusParams {
    /// The transition request ID returned by move_task
    #[schemars(description = "The transition request ID returned by move_task")]
    pub request_id: String,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CheckConflictsParams {
    /// Optional task ID. If omitted, checks all tasks in Review status.
    #[schemars(description = "Optional task ID. If omitted, checks all tasks in Review status.")]
    pub task_id: Option<String>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetNotificationsParams {
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadPaneParams {
    /// The task ID (UUID)
    #[schemars(description = "The task ID (UUID)")]
    pub task_id: String,
    /// Number of lines to read from the end of the pane (default 50)
    #[schemars(description = "Number of lines to read from the end of the pane (default 50)")]
    pub lines: Option<i32>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SendToTaskParams {
    /// The task ID (UUID)
    #[schemars(description = "The task ID (UUID)")]
    pub task_id: String,
    /// Message to send to the task's agent pane (followed by Enter). Max 4096 bytes, no null bytes.
    #[schemars(
        description = "Message to send to the task's agent pane (followed by Enter). Max 4096 bytes."
    )]
    pub message: String,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateTaskParams {
    /// Task title
    #[schemars(description = "Task title")]
    pub title: String,
    /// Task description (what to implement, context, approach hints)
    #[schemars(description = "Task description (what to implement, context, approach hints)")]
    pub description: Option<String>,
    /// Workflow plugin name (defaults to project's active plugin)
    #[schemars(description = "Workflow plugin name (defaults to project's active plugin)")]
    pub plugin: Option<String>,
    /// Comma-separated task IDs that this task depends on
    #[schemars(
        description = "Comma-separated task IDs that this task depends on (must complete before this task starts)"
    )]
    pub referenced_tasks: Option<String>,
    /// Base branch to create worktree from (defaults to project's main branch)
    #[schemars(
        description = "Base branch to create the worktree from (e.g. another task's branch for stacked PRs). Defaults to project's main branch."
    )]
    pub base_branch: Option<String>,
    /// `task` (default) or `epic`.
    #[schemars(
        description = "\"task\" (default) or \"epic\". An epic is researched and then split into child tasks; it never enters Planning/Running/Review and closes itself once every child is Done."
    )]
    pub kind: Option<String>,
    /// The epic this task belongs to.
    #[schemars(
        description = "ID of the epic this task belongs to (an open epic). Not a dependency — use referenced_tasks for ordering. An epic cannot have a parent."
    )]
    pub parent_id: Option<String>,
    /// The workspace repository the task runs in.
    #[schemars(
        description = "Workspace boards only: the repository this task runs in (a path or name from list_repos). Required for a task, optional for an epic; must be omitted on a single-repo project."
    )]
    pub repo: Option<String>,
    /// The agent profile (account) the task launches under.
    #[schemars(
        description = "Agent profile (account) the task launches under: a name from get_config's profiles. Omit to follow the repo's (workspace) else the board's default_profile."
    )]
    pub profile: Option<String>,
    /// Priority: none, low, medium, high, urgent (or 0-4).
    #[schemars(
        description = "Priority: \"none\" (default), \"low\", \"medium\", \"high\" or \"urgent\" (or 0-4). The board, list_tasks and the dependency graph sort by priority first (urgent on top)."
    )]
    pub priority: Option<String>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BatchTask {
    /// Task title
    #[schemars(description = "Task title")]
    pub title: String,
    /// Task description
    #[schemars(description = "Task description (what to implement, context, approach hints)")]
    pub description: Option<String>,
    /// Workflow plugin name (defaults to project's active plugin)
    #[schemars(description = "Workflow plugin name (defaults to project's active plugin)")]
    pub plugin: Option<String>,
    /// Indices (0-based) into the tasks array that this task depends on
    #[schemars(
        description = "Indices (0-based) into the tasks array that this task depends on. Referenced tasks must have a lower index (no forward references)."
    )]
    pub depends_on: Option<Vec<usize>>,
    /// Base branch to create worktree from (defaults to project's main branch)
    #[schemars(
        description = "Base branch to create the worktree from (e.g. another task's branch for stacked PRs). Defaults to project's main branch."
    )]
    pub base_branch: Option<String>,
    /// IDs of existing tasks this task depends on
    #[schemars(
        description = "IDs of existing tasks this task depends on (e.g. an epic's existing children). Combined with depends_on."
    )]
    pub depends_on_ids: Option<Vec<String>>,
    /// The epic this task belongs to (overrides the batch-level parent_id)
    #[schemars(
        description = "ID of the epic this task belongs to. Overrides the batch-level parent_id."
    )]
    pub parent_id: Option<String>,
    /// Priority: none, low, medium, high, urgent (or 0-4).
    #[schemars(
        description = "Priority: \"none\" (default), \"low\", \"medium\", \"high\" or \"urgent\" (or 0-4). The board, list_tasks and the dependency graph sort by priority first (urgent on top)."
    )]
    pub priority: Option<String>,
    /// The workspace repository the task runs in (overrides the batch-level repo).
    #[schemars(
        description = "Workspace boards only: the repository this task runs in (from list_repos). Overrides the batch-level repo; defaults to the parent epic's repo."
    )]
    pub repo: Option<String>,
    /// The agent profile (account) the task launches under.
    #[schemars(
        description = "Agent profile (account) for this task, from get_config's profiles. Overrides the batch-level profile."
    )]
    pub profile: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateTasksBatchParams {
    /// Array of tasks to create, with index-based dependency wiring
    #[schemars(
        description = "Array of tasks to create. Use depends_on with 0-based indices to wire dependencies between them."
    )]
    pub tasks: Vec<BatchTask>,
    /// The epic every task in the batch belongs to
    #[schemars(
        description = "ID of the epic every task in this batch belongs to (an open epic). Used by an epic split."
    )]
    pub parent_id: Option<String>,
    /// Default repository for every task in the batch.
    #[schemars(
        description = "Workspace boards only: the repository for every task in the batch that does not name its own."
    )]
    pub repo: Option<String>,
    /// The agent profile (account) the task launches under.
    #[schemars(
        description = "Agent profile (account) for every task in the batch that does not name its own, from get_config's profiles."
    )]
    pub profile: Option<String>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateTaskParams {
    /// The task ID (UUID) to update
    #[schemars(description = "The task ID (UUID) to update. Only backlog tasks can be updated.")]
    pub task_id: String,
    /// New title (if provided)
    #[schemars(description = "New task title")]
    pub title: Option<String>,
    /// New description (if provided)
    #[schemars(description = "New task description")]
    pub description: Option<String>,
    /// New plugin (if provided)
    #[schemars(description = "New workflow plugin name")]
    pub plugin: Option<String>,
    /// New referenced tasks (if provided, replaces existing)
    #[schemars(
        description = "Comma-separated task IDs that this task depends on (replaces existing dependencies)"
    )]
    pub referenced_tasks: Option<String>,
    /// New base branch (if provided)
    #[schemars(
        description = "Base branch to create the worktree from (e.g. another task's branch for stacked PRs)"
    )]
    pub base_branch: Option<String>,
    /// New parent epic (if provided); an empty string detaches the task
    #[schemars(
        description = "ID of the epic this task belongs to (an open epic); an empty string detaches it from its epic"
    )]
    pub parent_id: Option<String>,
    /// New repository (workspace boards only); an empty string clears it (epics only).
    #[schemars(
        description = "Workspace boards only: the repository this task runs in (from list_repos). An empty string clears it, which only an epic may do. Not once the task has a worktree."
    )]
    pub repo: Option<String>,
    /// The agent profile (account) the task launches under.
    #[schemars(
        description = "Agent profile (account) the task launches under, from get_config's profiles. An empty string clears it (the repo's, else the board's default_profile applies). Not once the task has a session: an agent resumes from its profile's session store."
    )]
    pub profile: Option<String>,
    /// Priority: none, low, medium, high, urgent (or 0-4).
    #[schemars(
        description = "Priority: \"none\" (default), \"low\", \"medium\", \"high\" or \"urgent\" (or 0-4). Allowed in any status (other fields are Backlog-only). The board, list_tasks and the dependency graph sort by priority first (urgent on top)."
    )]
    pub priority: Option<String>,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeleteTaskParams {
    /// The task ID (UUID) to delete
    #[schemars(description = "The task ID (UUID) to delete. Only backlog tasks can be deleted.")]
    pub task_id: String,
    /// Project ID (required in global mode — call list_projects first to get IDs).
    #[schemars(
        description = "Project ID. Required in global mode. Call list_projects first to get project IDs."
    )]
    pub project_id: Option<String>,
}

/// Checks that `parent_id` names an epic a task may be filed under: one that
/// exists, is an epic, and is not Done.
fn validate_parent_epic(db: &Database, parent_id: &str) -> Result<(), String> {
    match db.get_task(parent_id) {
        Ok(Some(p)) if !p.is_epic() => Err(format!(
            "Error: parent {} is not an epic ('{}')",
            parent_id, p.title
        )),
        Ok(Some(p)) if p.status == TaskStatus::Done => Err(format!(
            "Error: epic '{}' is closed — every child is Done",
            p.title
        )),
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(format!("Error: parent epic not found: {}", parent_id)),
        Err(e) => Err(format!("Error checking parent epic: {}", e)),
    }
}

/// Parses a `kind` parameter: `task` (the default) or `epic`.
fn parse_kind(kind: Option<&str>) -> Result<TaskKind, String> {
    match kind.map(str::trim) {
        None | Some("") | Some("task") => Ok(TaskKind::Task),
        Some("epic") => Ok(TaskKind::Epic),
        Some(other) => Err(format!(
            "Error: unknown kind {:?}; use \"task\" or \"epic\"",
            other
        )),
    }
}

/// Parses an optional `priority` argument. `None` when not given.
fn parse_priority(priority: Option<&str>) -> Result<Option<crate::db::TaskPriority>, String> {
    match priority {
        None => Ok(None),
        Some(p) => crate::db::TaskPriority::from_str(p).map(Some).ok_or_else(|| {
            format!(
                "Error: unknown priority {:?}; use none, low, medium, high or urgent (or 0-4)",
                p
            )
        }),
    }
}

// === Response types ===

#[derive(Serialize)]
struct ProjectSummary {
    id: String,
    name: String,
    path: String,
}

/// One card, as a polling caller sees it.
///
/// Every optional field is omitted when empty, and the description only on
/// request: this is the response a supervising session receives most, and it
/// re-reads each one on every later turn. Measured on a 14-task run,
/// descriptions were 80% of a listing's bytes — text the caller wrote itself
/// when it created the tasks.
#[derive(Serialize)]
struct TaskSummary {
    id: String,
    title: String,
    /// `task` or `epic`.
    kind: String,
    /// The epic this task belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    /// The workspace repository the task runs in.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    /// The agent profile the task names. Absent means the board's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    /// An epic's derived state: backlog, researching, tracking or done.
    #[serde(skip_serializing_if = "Option::is_none")]
    epic_state: Option<String>,
    /// low, medium, high or urgent. Absent for no priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
    /// An epic's children: how many are Done of how many.
    #[serde(skip_serializing_if = "Option::is_none")]
    children: Option<crate::db::EpicProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    status: String,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    referenced_tasks: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_branch: Option<String>,
    /// Why the task was flagged for a person — a merge conflict, an
    /// escalation. Present only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    escalation_note: Option<String>,
    deps_satisfied: bool,
    /// The TUI's published phase status, or `None` when nothing has been
    /// observed for this task. Weigh it against `phase_age_secs` rather than
    /// treating it as live — with no TUI running, nothing refreshes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase_status: Option<String>,
    /// How many seconds ago that status was observed. The refresh republishes
    /// every live task on every pass, so a small age means "seen just now" and
    /// a large one means nothing is watching this board — which is a different
    /// problem from a task that is genuinely idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase_age_secs: Option<i64>,
}

/// The settings that decide how a run behaves, already merged.
///
/// Only the fields a caller acts on. The theme is not here — nothing driving
/// the board makes a decision from it — and neither is anything secret.
#[derive(Serialize)]
struct EffectiveConfig {
    /// Where these values came from, so a caller can say *which* file to edit
    /// rather than guess at `~/.config/agtx/config.toml`.
    global_config_path: String,
    project_config_path: String,
    project_config_exists: bool,
    /// Whether agtx answers agents' trust and bypass-permission dialogs. When
    /// false, an unattended run parks every task as `blocked` on its first
    /// dialog with nobody to answer it. Global-only: a project config cannot
    /// set this, because a repository must not be able to grant itself trust.
    auto_trust: bool,
    default_agent: String,
    /// Per-phase overrides. A phase absent here uses `default_agent`.
    phase_agents: serde_json::Value,
    worktree_enabled: bool,
    skip_worktree: bool,
    auto_cleanup: bool,
    /// Empty means auto-detect (main, then master).
    base_branch: String,
    worktree_dir: String,
    branch_prefix: String,
    workflow_plugin: Option<String>,
    agent_hooks: bool,
    github_url: Option<String>,
    /// This board is a workspace: each task runs in one of `repos`.
    workspace: bool,
    /// A workspace's repositories, as paths relative to it. Empty otherwise.
    repos: Vec<String>,
    /// The profile a task launches under when it names none: the project's
    /// `default_profile`, else the global one. Absent means the agents' own
    /// default config homes.
    #[serde(skip_serializing_if = "Option::is_none")]
    default_profile: Option<String>,
    /// Defined agent profiles (global config only): name → agent → config
    /// directory. What `profile` on create_task / update_task takes.
    profiles: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

/// One repository of a workspace, as `list_repos` reports it.
#[derive(Serialize)]
struct RepoSummary {
    /// Display name — the directory's own name.
    name: String,
    /// Path relative to the workspace: what `repo` takes and a task stores.
    path: String,
    /// Absolute path.
    root: String,
    /// Base branch worktrees are cut from; empty means auto-detect.
    base_branch: String,
    /// Whether the repository's own `.agtx/config.toml` is trusted (its
    /// scripts and `copy_files` run).
    trusted: bool,
    /// The profile this repository's tasks launch under when they name none:
    /// its own `default_profile`, else the board's.
    #[serde(skip_serializing_if = "Option::is_none")]
    default_profile: Option<String>,
}

/// The board, plus the one fact that says whether any of it is live.
///
/// `tui_connected` belongs at board level rather than on each card: it is one
/// answer for the whole project, and repeating it per task would imply it could
/// differ between them. It is wrapped around the task list rather than offered
/// as a separate tool because a caller needs it on *every* poll — a separate
/// call is one a polling loop will skip, and skipping it means reading frozen
/// rows as live state.
#[derive(Serialize)]
struct BoardListing {
    /// Whether a TUI has beaten recently. When false, nothing is executing
    /// queued transitions and every `phase_status` below is frozen at whatever
    /// was last observed — stale, not current.
    tui_connected: bool,
    tasks: Vec<TaskSummary>,
}

/// The answer to `wait_for_board_change`: only what differs from what this
/// session was last shown.
#[derive(Serialize)]
struct BoardChanges {
    tui_connected: bool,
    /// True when the wait ran out with nothing needing the caller. `tasks` can
    /// still be non-empty — moves into states that ask nothing of it, such as
    /// a task starting to work, are reported but do not wake a wait.
    timed_out: bool,
    tasks: Vec<TaskSummary>,
    /// Ids of tasks this session was shown that no longer exist.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    removed: Vec<String>,
    /// Outcomes of `move_task` requests this session queued, since it was last
    /// told. What makes polling `get_transition_status` unnecessary.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    transitions: Vec<ResolvedTransition>,
}

#[derive(Debug, Serialize, Clone)]
struct ResolvedTransition {
    request_id: String,
    task_id: String,
    action: String,
    /// `completed` or `error`.
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A `move_task` request this session queued and has not been told the
/// outcome of.
#[derive(Debug, Clone)]
struct QueuedMove {
    request_id: String,
    task_id: String,
    action: String,
}

/// One MCP session's view of one board, for `wait_for_board_change`.
///
/// Kept in the server because the server *is* the session: each client spawns
/// its own `agtx mcp-serve` over stdio, so this map lives exactly as long as
/// the caller it describes.
#[derive(Debug, Default)]
struct SessionBoard {
    view: BoardView,
    queued: Vec<QueuedMove>,
    /// Outcomes found by a poll but not yet returned to the caller.
    resolved: Vec<ResolvedTransition>,
}

/// One pass of a wait, read and folded into the session's view.
struct BoardPoll {
    snapshot: Vec<(TaskSummary, TaskMark)>,
    tui_connected: bool,
    wake: bool,
}

/// How long a wait lasts when the caller does not say.
const DEFAULT_WAIT_SECS: u64 = 300;
/// The longest wait a caller can ask for. A timeout is cheap — one turn — and
/// a cap keeps a stuck call from outliving a client's own tool-call limit.
const MAX_WAIT_SECS: u64 = 900;
/// How often a wait re-reads the board. The TUI refreshes phase status every
/// two seconds, so reading faster than this finds nothing new.
const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Serialize)]
struct TaskDetail {
    id: String,
    title: String,
    /// `task` or `epic`.
    kind: String,
    /// The epic this task belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    /// The workspace repository the task runs in.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    /// The agent profile the task names; absent means the board's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    /// The profile it launches (or launched) under: `profile`, else its
    /// workspace repository's `default_profile`, else the board's. Absent means the agents' own default homes.
    #[serde(skip_serializing_if = "Option::is_none")]
    effective_profile: Option<String>,
    /// An epic's derived state: backlog, researching, tracking or done.
    #[serde(skip_serializing_if = "Option::is_none")]
    epic_state: Option<String>,
    /// An epic's progress: children Done of children total.
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<crate::db::EpicProgress>,
    /// An epic's children, in board order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<ChildTask>,
    /// none, low, medium, high or urgent.
    priority: String,
    /// Manual order within the priority level, ascending (set by the board's
    /// J/K keys).
    position: i64,
    /// Archived: off the board, kept for references and history. Only present
    /// when true — a task read by id is the one way to see an archived row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    archived: bool,
    description: Option<String>,
    status: String,
    agent: String,
    project_id: String,
    session_name: Option<String>,
    worktree_path: Option<String>,
    branch_name: Option<String>,
    pr_number: Option<i32>,
    pr_url: Option<String>,
    plugin: Option<String>,
    cycle: i32,
    referenced_tasks: Option<String>,
    base_branch: Option<String>,
    escalation_note: Option<String>,
    created_at: String,
    updated_at: String,
    /// Whether all referenced_tasks (dependencies) are in Review or Done.
    deps_satisfied: bool,
    /// Dependencies that are not yet in Review or Done status.
    blocking_tasks: Vec<BlockingTask>,
    /// Tasks that depend on this one (list it in their referenced_tasks).
    dependents: Vec<BlockingTask>,
    /// Actions the orchestrator can take on this task given its current status and plugin rules.
    allowed_actions: Vec<String>,
    /// The agent's own report of what it is doing: "working", "blocked",
    /// "waiting" or "ended". Absent when the agent reports nothing (hooks
    /// disabled, or an agent that does not support them).
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_state: Option<String>,
    /// What the agent is waiting for, when `agent_state` is "blocked". This is
    /// the permission prompt or question text the agent itself reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked_reason: Option<String>,
    /// The TUI's own verdict on the phase: working, blocked, idle, ready or
    /// exited. Distinct from `agent_state`, which is what the agent reports
    /// about itself — this one also covers agents with no hooks, and is the
    /// only signal that can say `ready` (the phase artifact exists) or
    /// `exited` (the window is gone).
    #[serde(skip_serializing_if = "Option::is_none")]
    phase_status: Option<String>,
    /// How many seconds ago `phase_status` was observed. See `TaskSummary`.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase_age_secs: Option<i64>,
    /// Whether a TUI is running for this project. When false, `phase_status` is
    /// frozen rather than current, and no queued transition will execute.
    tui_connected: bool,
}

#[derive(Serialize)]
struct ChildTask {
    id: String,
    title: String,
    status: String,
}

#[derive(Serialize)]
struct BlockingTask {
    id: String,
    title: String,
    status: String,
}

#[derive(Serialize)]
struct MoveTaskResult {
    request_id: String,
    message: String,
}

#[derive(Serialize)]
struct TransitionStatusResult {
    request_id: String,
    status: String,
    error: Option<String>,
}

#[derive(Serialize)]
struct ConflictCheckResult {
    task_id: String,
    title: String,
    branch_name: Option<String>,
    has_conflicts: bool,
    conflicting_files: Vec<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct CheckConflictsResponse {
    main_branch: String,
    results: Vec<ConflictCheckResult>,
}

#[derive(Serialize)]
struct NotificationItem {
    message: String,
    created_at: String,
}

#[derive(Serialize)]
struct GetNotificationsResponse {
    notifications: Vec<NotificationItem>,
}

#[derive(Serialize)]
struct ReadPaneResponse {
    task_id: String,
    session_name: String,
    content: String,
    lines_requested: i32,
}

#[derive(Serialize)]
struct SendToTaskResponse {
    task_id: String,
    session_name: String,
    success: bool,
    message: String,
}

#[derive(Serialize)]
struct CreateTaskResponse {
    id: String,
    title: String,
    status: String,
}

#[derive(Serialize)]
struct BatchTaskResponse {
    index: usize,
    id: String,
    title: String,
}

#[derive(Serialize)]
struct CreateTasksBatchResponse {
    created: Vec<BatchTaskResponse>,
    count: usize,
}

#[derive(Serialize)]
struct UpdateTaskResponse {
    id: String,
    title: String,
    updated_fields: Vec<String>,
}

#[derive(Serialize)]
struct DeleteTaskResponse {
    id: String,
    title: String,
    message: String,
}

/// How long a TUI heartbeat stays trusted. Three beats of the TUI's
/// `TRANSITION_POLL_INTERVAL`, so one missed tick is not read as a disconnect —
/// the same window the web API applies, since the two answer the same question.
const TUI_HEARTBEAT_STALE_AFTER: chrono::Duration = chrono::Duration::seconds(6);

// === MCP Server ===

#[derive(Debug, Clone)]
pub struct AgtxMcpServer {
    mode: ServerMode,
    /// When each project's `board_watch` row was last marked, so a read burst
    /// costs one write rather than one per tool call. Shared across clones
    /// because rmcp clones the server per request.
    watched: Arc<Mutex<HashMap<String, Instant>>>,
    /// What this session has been shown of each project's board, keyed by
    /// project path. Shared across clones for the same reason as `watched`.
    boards: Arc<Mutex<HashMap<String, SessionBoard>>>,
    tool_router: ToolRouter<Self>,
}

impl AgtxMcpServer {
    fn new(mode: ServerMode) -> Self {
        Self {
            mode,
            watched: Arc::new(Mutex::new(HashMap::new())),
            boards: Arc::new(Mutex::new(HashMap::new())),
            tool_router: Self::tool_router(),
        }
    }

    fn project_key(&self, project_id: Option<&str>) -> Result<String, String> {
        self.resolve_project_path(project_id)
            .map(|p| p.to_string_lossy().to_string())
    }

    /// Run `f` on this session's view of a project's board.
    fn with_board<R>(&self, key: &str, f: impl FnOnce(&mut SessionBoard) -> R) -> R {
        let mut boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        f(boards.entry(key.to_string()).or_default())
    }

    /// When the agent's hook last reported a turn boundary — see
    /// [`TaskMark::turn_ts`].
    fn turn_ts(hook: Option<&AgentHookStatus>) -> Option<i64> {
        hook.filter(|h| h.state != HookState::Working).map(|h| h.ts)
    }

    /// Summaries of `tasks`, each with the mark a wait compares.
    ///
    /// One runtime query for the whole board rather than one per task: this is
    /// what a polling caller runs most, and the one that grows with the project.
    fn board_snapshot(
        db: &Database,
        tasks: Vec<Task>,
        include_description: bool,
    ) -> Vec<(TaskSummary, TaskMark)> {
        let runtime = db.list_task_runtime().unwrap_or_default();
        let now = chrono::Utc::now().timestamp();
        let epic_info: std::collections::HashMap<String, (String, crate::db::EpicProgress)> =
            tasks
                .iter()
                .filter(|t| t.is_epic())
                .map(|e| {
                    let children: Vec<&Task> = tasks
                        .iter()
                        .filter(|c| c.parent_id.as_deref() == Some(e.id.as_str()))
                        .collect();
                    let state =
                        crate::db::epic_state(e, &children, e.session_name.is_some());
                    (
                        e.id.clone(),
                        (state.as_str().to_string(), crate::db::EpicProgress::of(&children)),
                    )
                })
                .collect();
        tasks
            .into_iter()
            .map(|t| {
                let deps_satisfied = db.deps_satisfied(&t);
                let (epic_state, children) = match epic_info.get(&t.id) {
                    Some((state, progress)) => (Some(state.clone()), Some(*progress)),
                    None => (None, None),
                };
                let (phase_status, phase_age_secs) =
                    Self::runtime_fields(runtime.iter().find(|r| r.task_id == t.id), t.status);
                let hook = t.worktree_path.as_ref().and_then(|wt| {
                    crate::agent::hook_status::read_status(std::path::Path::new(wt), &t.id, now)
                });
                let mark = TaskMark {
                    status: t.status,
                    phase_status: phase_status.clone(),
                    turn_ts: Self::turn_ts(hook.as_ref()),
                    deps_satisfied,
                    escalation_note: t.escalation_note.clone(),
                    epic: t.is_epic(),
                };
                let summary = TaskSummary {
                    phase_status,
                    phase_age_secs,
                    kind: t.kind.as_str().to_string(),
                    parent_id: t.parent_id,
                    repo: t.repo_path,
                    profile: t.profile,
                    epic_state,
                    children,
                    priority: (t.priority != crate::db::TaskPriority::None)
                        .then(|| t.priority.as_str().to_string()),
                    id: t.id,
                    title: t.title,
                    description: t.description.filter(|_| include_description),
                    status: t.status.as_str().to_string(),
                    agent: t.agent,
                    branch_name: t.branch_name,
                    pr_url: t.pr_url,
                    plugin: t.plugin,
                    referenced_tasks: t.referenced_tasks,
                    base_branch: t.base_branch,
                    escalation_note: t.escalation_note,
                    deps_satisfied,
                };
                (summary, mark)
            })
            .collect()
    }

    /// Record what a read tool just showed the caller, so the next wait does
    /// not wake to show it again.
    fn remember_seen<'a>(
        &self,
        project_id: Option<&str>,
        seen: impl IntoIterator<Item = (&'a str, &'a TaskMark)>,
        tui_connected: bool,
    ) {
        if let Ok(key) = self.project_key(project_id) {
            self.with_board(&key, |b| b.view.mark_seen(seen, tui_connected));
        }
    }

    /// One pass of a wait. Synchronous on purpose: the database handle and the
    /// lock both stay inside it, so nothing is held across the wait's sleep.
    fn poll_board(&self, project_id: Option<&str>, key: &str) -> Result<BoardPoll, String> {
        // A wait is a reader for its whole length, not just when it starts: the
        // TUI stops publishing phase status once nobody has read it for a while.
        self.note_board_watched(project_id);
        let db = self.open_project_db_for(project_id)?;
        let tasks = db
            .get_board_tasks()
            .map_err(|e| format!("Error listing tasks: {}", e))?;
        let snapshot = Self::board_snapshot(&db, tasks, false);
        let tui_connected = self.tui_connected(project_id);
        let marks: Vec<(String, TaskMark)> = snapshot
            .iter()
            .map(|(s, m)| (s.id.clone(), m.clone()))
            .collect();

        let wake = self.with_board(key, |board| {
            // A failed move wakes: nothing on the board shows it, so it is the
            // one outcome the caller cannot learn any other way. A completed
            // one does not — the status it changed is already on the board.
            let mut failed = false;
            for q in std::mem::take(&mut board.queued) {
                match db.get_transition_request(&q.request_id) {
                    Ok(Some(req)) if req.processed_at.is_some() => {
                        failed |= req.error.is_some();
                        board.resolved.push(ResolvedTransition {
                            request_id: q.request_id,
                            task_id: q.task_id,
                            action: q.action,
                            status: if req.error.is_some() {
                                "error"
                            } else {
                                "completed"
                            }
                            .to_string(),
                            error: req.error,
                        });
                    }
                    // Processed requests are deleted after an hour; one gone
                    // before a wait saw it has nothing left to report.
                    Ok(None) => {}
                    _ => board.queued.push(q),
                }
            }
            board.view.poll(&marks, tui_connected) || failed
        });
        Ok(BoardPoll {
            snapshot,
            tui_connected,
            wake,
        })
    }

    /// Answer a wait with what changed, and record that the caller has seen it.
    fn answer_wait(&self, key: &str, poll: BoardPoll, timed_out: bool) -> String {
        let marks: Vec<(String, TaskMark)> = poll
            .snapshot
            .iter()
            .map(|(s, m)| (s.id.clone(), m.clone()))
            .collect();
        let (diff, transitions) = self.with_board(key, |board| {
            (
                board.view.report(&marks, poll.tui_connected),
                std::mem::take(&mut board.resolved),
            )
        });
        let changed: std::collections::HashSet<String> = diff.changed.into_iter().collect();
        let changes = BoardChanges {
            tui_connected: poll.tui_connected,
            timed_out,
            tasks: poll
                .snapshot
                .into_iter()
                .filter(|(s, _)| changed.contains(&s.id))
                .map(|(s, _)| s)
                .collect(),
            removed: diff.removed,
            transitions,
        };
        serde_json::to_string_pretty(&changes)
            .unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    /// Tell the TUI someone is reading this board, so it starts publishing
    /// `task_runtime`.
    ///
    /// Publishing is gated on a recent reader because a board nobody reads
    /// should cost no writes. An MCP client is such a reader — without this the
    /// orchestrator and any oneshot session poll a table that is never written,
    /// and every task reports no phase status forever.
    ///
    /// Throttled on the same reasoning as the web server's copy: the question
    /// it answers resolves in minutes, and `get_task` is called once per task
    /// in a polling loop.
    fn note_board_watched(&self, project_id: Option<&str>) {
        const NOTE_INTERVAL: Duration = Duration::from_secs(30);
        let Ok(path) = self.resolve_project_path(project_id) else {
            return;
        };
        let key = path.to_string_lossy().to_string();
        {
            let mut watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
            if watched
                .get(&key)
                .is_some_and(|at| at.elapsed() < NOTE_INTERVAL)
            {
                return;
            }
            watched.insert(key.clone(), Instant::now());
        }
        if let Ok(db) = Database::open_global() {
            let _ = db.note_board_watched(&key);
        }
    }

    /// Whether a TUI has beaten for this project recently enough to be draining
    /// the queue and refreshing phase status.
    ///
    /// Without this a caller can only *infer* a dead board from `phase_age_secs`
    /// climbing across every task at once — and until it does, a frozen row
    /// reads as live state: a task shows `blocked` while its agent works
    /// normally.
    fn tui_connected(&self, project_id: Option<&str>) -> bool {
        let Ok(path) = self.resolve_project_path(project_id) else {
            return false;
        };
        let Ok(db) = Database::open_global() else {
            return false;
        };
        db.tui_is_live(&path.to_string_lossy(), TUI_HEARTBEAT_STALE_AFTER)
            .unwrap_or(false)
    }

    /// The published phase status for a task, as `(status, age_secs)`.
    ///
    /// A row computed for a status the task has since left is withheld: it
    /// describes the previous phase, and its `updated_at` is fresh, so age alone
    /// cannot catch it. Returning nothing reads as "not yet observed", which is
    /// what it is.
    fn runtime_fields(
        rt: Option<&crate::db::TaskRuntime>,
        current: TaskStatus,
    ) -> (Option<String>, Option<i64>) {
        let rt = rt.filter(|r| r.status.is_none_or(|s| s == current));
        (
            rt.map(|r| r.phase_status.as_str().to_string()),
            rt.map(|r| (chrono::Utc::now() - r.updated_at).num_seconds()),
        )
    }

    /// Resolve a project path from an optional `project_id`.
    ///
    /// - In `Project` mode the fixed path is always returned; `project_id` is ignored.
    /// - In `Global` mode `project_id` is required and looked up in the global DB.
    fn resolve_project_path(&self, project_id: Option<&str>) -> Result<PathBuf, String> {
        match &self.mode {
            ServerMode::Project(path) => Ok(path.clone()),
            ServerMode::Global => {
                let pid = project_id.ok_or_else(|| {
                    "project_id is required in global mode. Call list_projects first to get project IDs.".to_string()
                })?;
                let global_db = Database::open_global()
                    .map_err(|e| format!("Failed to open global database: {}", e))?;
                match global_db.get_project_by_id(pid) {
                    // A joined project's id still resolves — to its workspace.
                    Ok(Some(p)) => Ok(crate::join::joined_redirect(&global_db, Path::new(&p.path))
                        .map(|(workspace, _)| workspace)
                        .unwrap_or_else(|| PathBuf::from(p.path))),
                    Ok(None) => Err(format!("Project not found: {}", pid)),
                    Err(e) => Err(format!("Failed to look up project: {}", e)),
                }
            }
        }
    }

    /// The workspace the project is, or `None` for a single-repo project.
    fn workspace_for(&self, project_id: Option<&str>) -> Option<crate::workspace::Workspace> {
        let path = self.resolve_project_path(project_id).ok()?;
        crate::workspace::Workspace::load(&path)
    }

    /// Open a project DB, resolving the path via `resolve_project_path`.
    fn open_project_db_for(&self, project_id: Option<&str>) -> Result<Database, String> {
        let path = self.resolve_project_path(project_id)?;
        Database::open_project(&path).map_err(|e| format!("Failed to open project database: {}", e))
    }

    fn open_global_db(&self) -> Result<Database, String> {
        Database::open_global().map_err(|e| format!("Failed to open global database: {}", e))
    }

    /// Get the project name from the project path.
    fn project_name_for(&self, project_id: Option<&str>) -> String {
        match self.resolve_project_path(project_id) {
            Ok(path) => path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            Err(_) => "unknown".to_string(),
        }
    }

    /// The merged config of the board `project_id` resolves to.
    fn merged_config_for(&self, project_id: Option<&str>) -> Option<crate::config::MergedConfig> {
        let path = self.resolve_project_path(project_id).ok()?;
        let global = GlobalConfig::load().unwrap_or_default();
        let project = ProjectConfig::load(&path).unwrap_or_default();
        Some(crate::config::MergedConfig::merge(&global, &project))
    }

    /// The profile `task` launches under: its own, else its workspace
    /// repository's `default_profile`, else the board's.
    fn task_effective_profile(&self, project_id: Option<&str>, task: &Task) -> Option<String> {
        let path = self.resolve_project_path(project_id).ok()?;
        let merged = self.merged_config_for(project_id)?;
        // `repo_path` names a repository only on a workspace board.
        let repo = task
            .repo_path
            .as_deref()
            .filter(|_| crate::workspace::is_workspace(&path));
        crate::workspace::RepoSettings::load(&path, repo, &merged, false)
            .effective_profile(task.profile.as_deref())
    }

    /// Validate a `profile` argument: `Ok(None)` for absent or empty (follow
    /// the board default), the name when it is defined, else an error naming
    /// the defined profiles.
    fn resolve_profile_param(
        &self,
        project_id: Option<&str>,
        given: Option<&str>,
    ) -> Result<Option<String>, String> {
        let Some(name) = given.map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(None);
        };
        let config = self
            .merged_config_for(project_id)
            .ok_or_else(|| "Error: could not resolve the project's config".to_string())?;
        validate_profile(&config, name)
    }

    /// Get the default agent and plugin from merged config.
    fn config_defaults_for(&self, project_id: Option<&str>) -> (String, Option<String>) {
        let global = GlobalConfig::load().unwrap_or_default();
        match self.resolve_project_path(project_id) {
            Ok(path) => {
                let project = ProjectConfig::load(&path).unwrap_or_default();
                let agent = project
                    .default_agent
                    .unwrap_or_else(|| global.default_agent.clone());
                let plugin = project.workflow_plugin.clone();
                (agent, plugin)
            }
            Err(_) => (global.default_agent.clone(), None),
        }
    }

    /// Which `move_task` actions a task permits, as the orchestrator.
    ///
    /// The web API asks the same question as [`CallerKind::Human`] and gets a
    /// different answer for Backlog — see [`crate::core::actions`].
    fn allowed_actions(&self, task: &Task, deps_satisfied: bool) -> Vec<String> {
        crate::core::actions::allowed_actions(task, deps_satisfied, CallerKind::Orchestrator)
    }
}

#[tool_router]
impl AgtxMcpServer {
    #[tool(description = "List all projects indexed by agtx")]
    fn list_projects(&self, _params: Parameters<ListProjectsParams>) -> String {
        tracing::info!(tool = "list_projects", "MCP tool called");
        match self.open_global_db() {
            Ok(db) => match db.get_all_projects() {
                Ok(projects) => {
                    // A project joined into a workspace is listed as the
                    // workspace; its own board is no longer the live one.
                    let summaries: Vec<ProjectSummary> = projects
                        .into_iter()
                        .filter(|p| {
                            p.joined_into.is_none()
                                || crate::join::joined_redirect(&db, Path::new(&p.path)).is_none()
                        })
                        .map(|p| ProjectSummary {
                            id: p.id,
                            name: p.name,
                            path: p.path,
                        })
                        .collect();
                    serde_json::to_string_pretty(&summaries)
                        .unwrap_or_else(|e| format!("Error serializing: {}", e))
                }
                Err(e) => format!("Error listing projects: {}", e),
            },
            Err(e) => e,
        }
    }

    #[tool(
        description = "Read the effective agtx configuration for a project — the global config merged with the project's own, which is what actually governs a run. Use this instead of reading ~/.config/agtx/config.toml: that path is not authoritative (AGTX_CONFIG_DIR relocates it), and a project config overrides much of it. Returns auto_trust (whether agents' trust dialogs are answered automatically — an unattended run needs this true), default_agent, per-phase agents, worktree settings, the active workflow plugin, and the paths both files live at."
    )]
    fn get_config(&self, Parameters(params): Parameters<GetConfigParams>) -> String {
        tracing::info!(tool = "get_config", project_id = ?params.project_id, "MCP tool called");
        let project_path = match self.resolve_project_path(params.project_id.as_deref()) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let global = GlobalConfig::load().unwrap_or_default();
        let project = ProjectConfig::load(&project_path).unwrap_or_default();
        let merged = crate::config::MergedConfig::merge(&global, &project);
        let workspace = crate::workspace::Workspace::load(&project_path);

        let project_config_path = project_path.join(".agtx").join("config.toml");
        let cfg = EffectiveConfig {
            global_config_path: GlobalConfig::config_path()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "<unresolved>".to_string()),
            project_config_exists: project_config_path.exists(),
            project_config_path: project_config_path.to_string_lossy().to_string(),
            auto_trust: merged.auto_trust,
            default_agent: merged.default_agent,
            phase_agents: serde_json::json!({
                "research": merged.phase_agents.research,
                "planning": merged.phase_agents.planning,
                "running": merged.phase_agents.running,
                "review": merged.phase_agents.review,
            }),
            worktree_enabled: merged.worktree_enabled,
            skip_worktree: merged.skip_worktree,
            auto_cleanup: merged.auto_cleanup,
            base_branch: merged.base_branch,
            worktree_dir: merged.worktree_dir,
            branch_prefix: merged.branch_prefix,
            workflow_plugin: merged.workflow_plugin,
            agent_hooks: merged.agent_hooks,
            github_url: merged.github_url,
            workspace: workspace.is_some(),
            repos: workspace
                .map(|w| w.repos.into_iter().map(|r| r.rel).collect())
                .unwrap_or_default(),
            default_profile: merged.default_profile,
            profiles: merged.profiles,
        };
        serde_json::to_string_pretty(&cfg).unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    #[tool(
        description = "List a workspace board's git repositories — what create_task / create_tasks_batch / update_task take as repo. A workspace is one board over several repositories; on a single-repo project this returns an empty list. In global mode, project_id is required — call list_projects first."
    )]
    fn list_repos(&self, Parameters(params): Parameters<GetConfigParams>) -> String {
        tracing::info!(tool = "list_repos", project_id = ?params.project_id, "MCP tool called");
        let project_path = match self.resolve_project_path(params.project_id.as_deref()) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let repos: Vec<RepoSummary> = match crate::workspace::Workspace::load(&project_path) {
            None => Vec::new(),
            Some(ws) => {
                let global = GlobalConfig::load().unwrap_or_default();
                let project = ProjectConfig::load(&project_path).unwrap_or_default();
                let merged = crate::config::MergedConfig::merge(&global, &project);
                ws.repos
                    .into_iter()
                    .map(|r| {
                        let settings = crate::workspace::RepoSettings::load(
                            &project_path,
                            Some(&r.rel),
                            &merged,
                            false,
                        );
                        RepoSummary {
                            name: r.name,
                            root: r.root.to_string_lossy().to_string(),
                            path: r.rel,
                            base_branch: settings.base_branch,
                            trusted: settings.trusted,
                            default_profile: settings.default_profile,
                        }
                    })
                    .collect()
            }
        };
        serde_json::to_string_pretty(&repos)
            .unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    #[tool(
        description = "List tasks for a project, optionally filtered by status (backlog, planning, running, review, done). Ordered by priority (urgent first), then the board's manual position — take startable or advanceable tasks in this order. Descriptions are left out unless include_description is true — get_task has the full task. To watch the board, call wait_for_board_change instead of calling this in a loop. In global mode, project_id is required — call list_projects first."
    )]
    fn list_tasks(&self, Parameters(params): Parameters<ListTasksParams>) -> String {
        tracing::info!(tool = "list_tasks", status = ?params.status, project_id = ?params.project_id, "MCP tool called");
        self.note_board_watched(params.project_id.as_deref());
        match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => {
                let tasks_result = if let Some(status_str) = &params.status {
                    match TaskStatus::from_str(status_str) {
                        Some(status) => db.get_tasks_by_status(status),
                        None => return format!("Invalid status: '{}'. Valid values: backlog, planning, running, review, done", status_str),
                    }
                } else {
                    db.get_board_tasks()
                };
                match tasks_result {
                    Ok(tasks) => {
                        let snapshot = Self::board_snapshot(
                            &db,
                            tasks,
                            params.include_description.unwrap_or(false),
                        );
                        let tui_connected = self.tui_connected(params.project_id.as_deref());
                        self.remember_seen(
                            params.project_id.as_deref(),
                            snapshot.iter().map(|(s, m)| (s.id.as_str(), m)),
                            tui_connected,
                        );
                        let listing = BoardListing {
                            tui_connected,
                            tasks: snapshot.into_iter().map(|(s, _)| s).collect(),
                        };
                        serde_json::to_string_pretty(&listing)
                            .unwrap_or_else(|e| format!("Error serializing: {}", e))
                    }
                    Err(e) => format!("Error listing tasks: {}", e),
                }
            }
            Err(e) => e,
        }
    }

    #[tool(
        description = "Get full details of a specific task by its ID. Includes allowed_actions based on the task's current status and plugin rules, blocking_tasks (unfinished dependencies) and dependents (tasks waiting on this one), and agent_state (working/blocked/waiting/ended) as reported by the agent itself — when it is \"blocked\", blocked_reason names what the agent is waiting for. In global mode, project_id is required — call list_projects first."
    )]
    fn get_task(&self, Parameters(params): Parameters<GetTaskParams>) -> String {
        tracing::info!(tool = "get_task", task_id = %params.task_id, "MCP tool called");
        self.note_board_watched(params.project_id.as_deref());
        match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => match db.get_task(&params.task_id) {
                Ok(Some(t)) => {
                    let deps_ok = db.deps_satisfied(&t);
                    let allowed = self.allowed_actions(&t, deps_ok);
                    let blocking = match &t.referenced_tasks {
                        Some(refs) if !refs.is_empty() => refs
                            .split(',')
                            .filter(|s| !s.is_empty())
                            .filter_map(|ref_id| {
                                db.get_task(ref_id)
                                    .ok()
                                    .flatten()
                                    .filter(|dep| {
                                        !matches!(dep.status, TaskStatus::Review | TaskStatus::Done)
                                    })
                                    .map(|dep| BlockingTask {
                                        id: dep.id,
                                        title: dep.title,
                                        status: dep.status.as_str().to_string(),
                                    })
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    // Read the agent's own status file, written by its hooks.
                    // Works cross-process precisely because it is a file rather
                    // than TUI state.
                    let hook = t.worktree_path.as_ref().and_then(|wt| {
                        crate::agent::hook_status::read_status(
                            std::path::Path::new(wt),
                            &t.id,
                            chrono::Utc::now().timestamp(),
                        )
                    });
                    let agent_state = hook.as_ref().map(|h| {
                        match h.state {
                            crate::agent::hook_status::HookState::Working => "working",
                            crate::agent::hook_status::HookState::Blocked => "blocked",
                            crate::agent::hook_status::HookState::Waiting => "waiting",
                            crate::agent::hook_status::HookState::Ended => "ended",
                        }
                        .to_string()
                    });
                    let blocked_reason = hook.as_ref().and_then(|h| h.message.clone());
                    let runtime = db.get_task_runtime(&params.task_id).ok().flatten();
                    let (phase_status, phase_age_secs) =
                        Self::runtime_fields(runtime.as_ref(), t.status);
                    let tui_connected = self.tui_connected(params.project_id.as_deref());
                    let mark = TaskMark {
                        status: t.status,
                        phase_status: phase_status.clone(),
                        turn_ts: Self::turn_ts(hook.as_ref()),
                        deps_satisfied: deps_ok,
                        escalation_note: t.escalation_note.clone(),
                        epic: t.is_epic(),
                    };
                    self.remember_seen(
                        params.project_id.as_deref(),
                        [(t.id.as_str(), &mark)],
                        tui_connected,
                    );

                    let child_tasks = if t.is_epic() {
                        db.get_children(&t.id).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let (epic_state, progress) = if t.is_epic() {
                        let refs: Vec<&Task> = child_tasks.iter().collect();
                        (
                            Some(
                                crate::db::epic_state(&t, &refs, t.session_name.is_some())
                                    .as_str()
                                    .to_string(),
                            ),
                            Some(crate::db::EpicProgress::of(&refs)),
                        )
                    } else {
                        (None, None)
                    };
                    let children = child_tasks
                        .into_iter()
                        .map(|c| ChildTask {
                            id: c.id,
                            title: c.title,
                            status: c.status.as_str().to_string(),
                        })
                        .collect();
                    let dependents = db
                        .dependents_of(&t.id)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|d| BlockingTask {
                            id: d.id,
                            title: d.title,
                            status: d.status.as_str().to_string(),
                        })
                        .collect();
                    let detail = TaskDetail {
                        priority: t.priority.as_str().to_string(),
                        position: t.position,
                        dependents,
                        phase_status,
                        phase_age_secs,
                        tui_connected,
                        kind: t.kind.as_str().to_string(),
                        parent_id: t.parent_id.clone(),
                        repo: t.repo_path.clone(),
                        effective_profile: self.task_effective_profile(
                            params.project_id.as_deref(),
                            &t,
                        ),
                        profile: t.profile.clone(),
                        epic_state,
                        progress,
                        children,
                        archived: t.is_archived(),
                        id: t.id,
                        title: t.title,
                        description: t.description,
                        status: t.status.as_str().to_string(),
                        agent: t.agent,
                        project_id: t.project_id,
                        session_name: t.session_name,
                        worktree_path: t.worktree_path,
                        branch_name: t.branch_name,
                        pr_number: t.pr_number,
                        pr_url: t.pr_url,
                        plugin: t.plugin,
                        cycle: t.cycle,
                        referenced_tasks: t.referenced_tasks,
                        base_branch: t.base_branch,
                        escalation_note: t.escalation_note,
                        created_at: t.created_at.to_rfc3339(),
                        updated_at: t.updated_at.to_rfc3339(),
                        deps_satisfied: deps_ok,
                        blocking_tasks: blocking,
                        allowed_actions: allowed,
                        agent_state,
                        blocked_reason,
                    };
                    serde_json::to_string_pretty(&detail)
                        .unwrap_or_else(|e| format!("Error serializing: {}", e))
                }
                Ok(None) => format!("Task not found: {}", params.task_id),
                Err(e) => format!("Error getting task: {}", e),
            },
            Err(e) => e,
        }
    }

    #[tool(
        description = "Block until something on the board needs you, then return only what changed since you last looked (via this tool, list_tasks or get_task). Wakes when a task reaches ready, idle, blocked or exited, reaches Done, becomes startable in Backlog, is escalated, appears or is deleted; when one of your move_task requests fails; or when the TUI connects or disconnects. A task merely starting to work does not wake it. The first call returns the whole board. Also reports the outcome of every move_task you queued, so get_transition_status is not needed. Use this as the polling loop instead of sleeping and calling list_tasks. timed_out: true means nothing needed you. In global mode, project_id is required — call list_projects first."
    )]
    async fn wait_for_board_change(
        &self,
        Parameters(params): Parameters<WaitForBoardChangeParams>,
    ) -> String {
        tracing::info!(tool = "wait_for_board_change", timeout_secs = ?params.timeout_secs, "MCP tool called");
        let timeout = Duration::from_secs(
            params
                .timeout_secs
                .unwrap_or(DEFAULT_WAIT_SECS)
                .clamp(1, MAX_WAIT_SECS),
        );
        let project_id = params.project_id.as_deref();
        let key = match self.project_key(project_id) {
            Ok(k) => k,
            Err(e) => return e,
        };
        let started = Instant::now();
        loop {
            let poll = match self.poll_board(project_id, &key) {
                Ok(p) => p,
                Err(e) => return e,
            };
            if poll.wake {
                return self.answer_wait(&key, poll, false);
            }
            if started.elapsed() >= timeout {
                return self.answer_wait(&key, poll, true);
            }
            tokio::time::sleep(WAIT_POLL_INTERVAL).await;
        }
    }

    #[tool(
        description = "Queue a task state transition. The agtx TUI will process it and execute all side effects (worktree creation, agent spawning, etc). Use get_transition_status to check completion — a transition out of Backlog waits for the single worktree-setup slot, so it stays 'pending' until its turn. Actions: research (start research phase for backlog task; on a task that already has a session, closes it and restarts research in the same worktree), move_forward, move_to_planning, move_to_running, move_to_review, move_to_done, move_to_done_and_merge (merge the task branch into its base branch in the project checkout first, and stay in Review if it conflicts — for unattended callers that integrate locally instead of through a PR), resume, escalate_to_user (flag task for user attention with an optional reason)"
    )]
    fn move_task(&self, Parameters(params): Parameters<MoveTaskParams>) -> String {
        tracing::info!(tool = "move_task", task_id = %params.task_id, action = %params.action, "MCP tool called");
        let valid_actions = crate::core::actions::ACTIONS;
        if !valid_actions.contains(&params.action.as_str()) {
            return format!(
                "Invalid action: '{}'. Valid actions: {}",
                params.action,
                valid_actions.join(", ")
            );
        }

        match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => {
                // Verify task exists
                let task = match db.get_task(&params.task_id) {
                    Ok(Some(t)) => t,
                    Ok(None) => return format!("Task not found: {}", params.task_id),
                    Err(e) => return format!("Error checking task: {}", e),
                };

                // Eagerly check dependency gates for forward transitions from Backlog
                let forward_actions = [
                    "move_forward",
                    "move_to_planning",
                    "move_to_running",
                    "research",
                ];
                if forward_actions.contains(&params.action.as_str())
                    && task.status == TaskStatus::Backlog
                    && !db.deps_satisfied(&task)
                {
                    return "Cannot advance task: dependencies not in Review/Done. Use get_task to see blocking_tasks.".to_string();
                }

                let mut req = TransitionRequest::new(&params.task_id, &params.action);
                req.reason = params.reason.clone();
                let request_id = req.id.clone();

                match db.create_transition_request(&req) {
                    Ok(()) => {
                        if let Ok(key) = self.project_key(params.project_id.as_deref()) {
                            self.with_board(&key, |b| {
                                b.queued.push(QueuedMove {
                                    request_id: request_id.clone(),
                                    task_id: params.task_id.clone(),
                                    action: params.action.clone(),
                                })
                            });
                        }
                        let result = MoveTaskResult {
                            request_id,
                            message: format!(
                                "Transition '{}' queued for task {}. The agtx TUI will process it shortly.",
                                params.action, params.task_id
                            ),
                        };
                        serde_json::to_string_pretty(&result)
                            .unwrap_or_else(|e| format!("Error serializing: {}", e))
                    }
                    Err(e) => format!("Error creating transition request: {}", e),
                }
            }
            Err(e) => e,
        }
    }

    #[tool(
        description = "Check the status of a queued transition request. Returns pending, completed, or error with details."
    )]
    fn get_transition_status(
        &self,
        Parameters(params): Parameters<GetTransitionStatusParams>,
    ) -> String {
        tracing::info!(tool = "get_transition_status", request_id = %params.request_id, "MCP tool called");
        match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => match db.get_transition_request(&params.request_id) {
                Ok(Some(req)) => {
                    let status = if req.processed_at.is_some() {
                        if req.error.is_some() {
                            "error"
                        } else {
                            "completed"
                        }
                    } else {
                        "pending"
                    };
                    let result = TransitionStatusResult {
                        request_id: req.id,
                        status: status.to_string(),
                        error: req.error,
                    };
                    serde_json::to_string_pretty(&result)
                        .unwrap_or_else(|e| format!("Error serializing: {}", e))
                }
                Ok(None) => format!("Transition request not found: {}", params.request_id),
                Err(e) => format!("Error getting transition status: {}", e),
            },
            Err(e) => e,
        }
    }

    #[tool(
        description = "Check if task branches have merge conflicts with the main branch. Pass a task_id to check one task, or omit it to check all Review tasks. Uses a read-only git check — no files are modified."
    )]
    fn check_conflicts(&self, Parameters(params): Parameters<CheckConflictsParams>) -> String {
        tracing::info!(tool = "check_conflicts", task_id = ?params.task_id, "MCP tool called");
        let project_path = match self.resolve_project_path(params.project_id.as_deref()) {
            Ok(p) => p,
            Err(e) => return e,
        };
        // A workspace board is not a repository: each task's branch is checked
        // against the main branch of its own repository instead.
        let workspace = crate::workspace::Workspace::load(&project_path);
        let main_branch = match crate::git::detect_main_branch(&project_path) {
            Ok(b) => b,
            Err(_) if workspace.is_some() => String::new(),
            Err(e) => return format!("Failed to detect main branch: {}", e),
        };

        let tasks = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => {
                if let Some(task_id) = &params.task_id {
                    match db.get_task(task_id) {
                        Ok(Some(t)) => vec![t],
                        Ok(None) => return format!("Task not found: {}", task_id),
                        Err(e) => return format!("Error getting task: {}", e),
                    }
                } else {
                    match db.get_tasks_by_status(TaskStatus::Review) {
                        Ok(tasks) => tasks,
                        Err(e) => return format!("Error listing review tasks: {}", e),
                    }
                }
            }
            Err(e) => return e,
        };

        let results: Vec<ConflictCheckResult> = tasks
            .into_iter()
            .map(|t| {
                let branch = match &t.branch_name {
                    Some(b) => b.clone(),
                    None => {
                        return ConflictCheckResult {
                            task_id: t.id,
                            title: t.title,
                            branch_name: None,
                            has_conflicts: false,
                            conflicting_files: vec![],
                            error: Some("No branch name set for this task".to_string()),
                        };
                    }
                };

                let repo_root = crate::workspace::task_repo_root(
                    &project_path,
                    t.repo_path.as_deref().filter(|_| workspace.is_some()),
                );
                let main_branch = if repo_root == project_path {
                    main_branch.clone()
                } else {
                    match crate::git::detect_main_branch(&repo_root) {
                        Ok(b) => b,
                        Err(e) => {
                            return ConflictCheckResult {
                                task_id: t.id,
                                title: t.title,
                                branch_name: Some(branch),
                                has_conflicts: false,
                                conflicting_files: vec![],
                                error: Some(format!("Failed to detect main branch: {}", e)),
                            }
                        }
                    }
                };
                match crate::git::check_merge_conflicts(&repo_root, &main_branch, &branch) {
                    Ok((has_conflicts, files)) => ConflictCheckResult {
                        task_id: t.id,
                        title: t.title,
                        branch_name: Some(branch),
                        has_conflicts,
                        conflicting_files: files,
                        error: None,
                    },
                    Err(e) => ConflictCheckResult {
                        task_id: t.id,
                        title: t.title,
                        branch_name: Some(branch),
                        has_conflicts: false,
                        conflicting_files: vec![],
                        error: Some(format!("{}", e)),
                    },
                }
            })
            .collect();

        let response = CheckConflictsResponse {
            main_branch,
            results,
        };
        serde_json::to_string_pretty(&response)
            .unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    #[tool(
        description = "Fetch and consume pending notifications. Returns new events (task created, phase completed, etc.) and removes them from the queue. Note: notifications are also pushed to your input automatically when you are idle, so you usually don't need to call this manually."
    )]
    fn get_notifications(&self, Parameters(params): Parameters<GetNotificationsParams>) -> String {
        tracing::info!(tool = "get_notifications", "MCP tool called");
        match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => match db.consume_notifications() {
                Ok(notifs) => {
                    let items: Vec<NotificationItem> = notifs
                        .into_iter()
                        .map(|n| NotificationItem {
                            message: n.message,
                            created_at: n.created_at.to_rfc3339(),
                        })
                        .collect();
                    let response = GetNotificationsResponse {
                        notifications: items,
                    };
                    serde_json::to_string_pretty(&response)
                        .unwrap_or_else(|e| format!("Error serializing: {}", e))
                }
                Err(e) => format!("Error fetching notifications: {}", e),
            },
            Err(e) => e,
        }
    }

    #[tool(
        description = "Read the last N lines of what a task's agent pane shows (default 50), blank rows at the bottom dropped. Use this to understand what the agent is showing — e.g., when a task has been idle for a while. An agent that draws full-screen, like Claude Code, keeps no history outside its visible screen, so nothing older than that screen can be read this way. Ask for only as many lines as you need: the answer stays in your context."
    )]
    fn read_pane_content(&self, Parameters(params): Parameters<ReadPaneParams>) -> String {
        tracing::info!(tool = "read_pane_content", task_id = %params.task_id, "MCP tool called");
        let db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        let task = match db.get_task(&params.task_id) {
            Ok(Some(t)) => t,
            Ok(None) => return format!("Task not found: {}", params.task_id),
            Err(e) => return format!("Error getting task: {}", e),
        };

        let session_name = match task.session_name {
            Some(ref s) => s.clone(),
            None => return format!("Task {} has no active session", params.task_id),
        };

        let lines = params.lines.unwrap_or(50).clamp(1, 10000);
        let lines_arg = format!("-{}", lines);

        let output = Command::new("tmux")
            .args([
                "-L",
                crate::tmux::agent_server(),
                "capture-pane",
                "-t",
                &session_name,
                "-p",
                "-S",
                &lines_arg,
            ])
            .output();

        match output {
            Ok(out) => {
                let content =
                    crate::tmux::pane_tail(&String::from_utf8_lossy(&out.stdout), lines as usize);
                let response = ReadPaneResponse {
                    task_id: params.task_id,
                    session_name,
                    content,
                    lines_requested: lines,
                };
                serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|e| format!("Error serializing: {}", e))
            }
            Err(e) => format!("Error reading pane content: {}", e),
        }
    }

    #[tool(
        description = "Send a message to a task's agent pane (followed by Enter). Works for tasks in Planning, Running or Review. Use this to nudge a stuck agent, answer a CLI prompt (e.g. 'y' for yes), or provide guidance. In Review it is how to give the reviewer a small fix to make in place, without moving the task back to Running — resume is for significant rework."
    )]
    fn send_to_task(&self, Parameters(params): Parameters<SendToTaskParams>) -> String {
        tracing::info!(tool = "send_to_task", task_id = %params.task_id, "MCP tool called");

        // Input validation: limit message length and reject null bytes
        const MAX_MESSAGE_LENGTH: usize = 4096;
        if params.message.len() > MAX_MESSAGE_LENGTH {
            return format!(
                "Error: message too long ({} bytes, max {})",
                params.message.len(),
                MAX_MESSAGE_LENGTH
            );
        }
        if params.message.contains('\x00') {
            return "Error: message contains null bytes".to_string();
        }

        let db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        let task = match db.get_task(&params.task_id) {
            Ok(Some(t)) => t,
            Ok(None) => return format!("Task not found: {}", params.task_id),
            Err(e) => return format!("Error getting task: {}", e),
        };

        // Review is included so a reviewer can be given a small fix in place;
        // see `accepts_task_input`.
        if !crate::core::actions::accepts_task_input(task.status) {
            return format!(
                "Error: task has no agent to receive input (current: {}). send_to_task works for Planning, Running and Review tasks.",
                task.status.as_str()
            );
        }

        let session_name = match task.session_name {
            Some(ref s) => s.clone(),
            None => return format!("Task {} has no active session", params.task_id),
        };

        // A bracketed paste, then a watched submit: the path agtx uses for every
        // other whole message, via `core::input::send_user_text`.
        //
        // Not a raw `send-keys` of the text, which loses the head of a long
        // message. Measured against Claude Code 2.1.268: a
        // 1644-byte message typed that way arrived as its last 622 bytes, the first
        // 1022 silently dropped, while the same bytes as a bracketed paste arrived
        // whole. tmux and the pty are not the cause — a raw-mode `cat` received
        // every byte by both methods — the agent's input handling discards the
        // start of a large typed burst. The agent then acts on the tail of an
        // instruction with its premise gone, which is worse than receiving nothing.
        let tmux_ops: Arc<dyn crate::tmux::TmuxOperations> = Arc::new(crate::tmux::RealTmuxOps);
        if !crate::core::input::send_user_text(&tmux_ops, &session_name, &params.message, true) {
            return format!("Error sending message to {}", session_name);
        }
        let response = SendToTaskResponse {
            task_id: params.task_id,
            session_name,
            success: true,
            message: format!("Message sent: {}", params.message),
        };
        serde_json::to_string_pretty(&response)
            .unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    #[tool(
        description = "Create a new task in the Backlog column. Returns the created task's ID. Set kind: \"epic\" to create an epic (researched, then split into child tasks with create_tasks_batch parent_id), or parent_id to file a task under an existing epic. Use create_tasks_batch for multiple tasks with dependencies. In global mode, project_id is required — call list_projects first."
    )]
    fn create_task(&self, Parameters(params): Parameters<CreateTaskParams>) -> String {
        tracing::info!(tool = "create_task", title = %params.title, "MCP tool called");
        let db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        let (default_agent, default_plugin) =
            self.config_defaults_for(params.project_id.as_deref());
        let project_name = self.project_name_for(params.project_id.as_deref());

        // Validate referenced task IDs exist
        if let Some(ref refs) = params.referenced_tasks {
            for ref_id in refs.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                match db.get_task(ref_id) {
                    Ok(Some(_)) => {}
                    Ok(None) => return format!("Error: referenced task not found: {}", ref_id),
                    Err(e) => return format!("Error checking referenced task: {}", e),
                }
            }
        }

        let kind = match parse_kind(params.kind.as_deref()) {
            Ok(k) => k,
            Err(e) => return e,
        };
        let priority = match parse_priority(params.priority.as_deref()) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let parent_id = params.parent_id.filter(|p| !p.trim().is_empty());
        if let Some(ref parent) = parent_id {
            if kind == TaskKind::Epic {
                return "Error: an epic cannot have a parent epic".to_string();
            }
            if let Err(e) = validate_parent_epic(&db, parent) {
                return e;
            }
        }

        let workspace = self.workspace_for(params.project_id.as_deref());
        // A task filed under an epic defaults to the epic's repository.
        let repo_given = params.repo.clone().or_else(|| {
            parent_id
                .as_deref()
                .and_then(|p| db.get_task(p).ok().flatten())
                .and_then(|epic| epic.repo_path)
                .filter(|_| workspace.is_some())
        });
        let repo_path = match crate::workspace::resolve_task_repo(
            workspace.as_ref(),
            repo_given.as_deref(),
            kind == TaskKind::Epic,
        ) {
            Ok(r) => r,
            Err(e) => return e,
        };

        let profile = match self
            .resolve_profile_param(params.project_id.as_deref(), params.profile.as_deref())
        {
            Ok(p) => p,
            Err(e) => return e,
        };

        let mut task = Task::new(&params.title, &default_agent, &project_name);
        task.description = params.description;
        task.kind = kind;
        task.parent_id = parent_id;
        task.repo_path = repo_path;
        task.profile = profile;
        // An epic always runs the built-in flow.
        task.plugin = if kind == TaskKind::Epic {
            Some(crate::core::actions::EPIC_PLUGIN.to_string())
        } else {
            params.plugin.or(default_plugin)
        };
        task.referenced_tasks = params.referenced_tasks;
        task.base_branch = params.base_branch;
        task.priority = priority.unwrap_or_default();

        match db.create_task(&task) {
            Ok(()) => {
                let response = CreateTaskResponse {
                    id: task.id,
                    title: task.title,
                    status: "backlog".to_string(),
                };
                serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|e| format!("Error serializing: {}", e))
            }
            Err(e) => format!("Error creating task: {}", e),
        }
    }

    #[tool(
        description = "Create multiple tasks at once with index-based dependency wiring. Each task's depends_on field uses 0-based indices into the tasks array (no forward references); depends_on_ids names existing tasks. parent_id (batch-level, or per task) files the tasks under an epic — this is how an epic is split. Returns all created task IDs. In global mode, project_id is required — call list_projects first."
    )]
    fn create_tasks_batch(&self, Parameters(params): Parameters<CreateTasksBatchParams>) -> String {
        tracing::info!(
            tool = "create_tasks_batch",
            count = params.tasks.len(),
            "MCP tool called"
        );
        if params.tasks.is_empty() {
            return "Error: tasks array is empty".to_string();
        }
        if params.tasks.len() > 50 {
            return "Error: maximum 50 tasks per batch".to_string();
        }

        // Pass 1: Validate priorities and index-based dependencies
        let mut priorities = Vec::with_capacity(params.tasks.len());
        for (i, batch_task) in params.tasks.iter().enumerate() {
            match parse_priority(batch_task.priority.as_deref()) {
                Ok(p) => priorities.push(p.unwrap_or_default()),
                Err(e) => return format!("task[{}] '{}': {}", i, batch_task.title, e),
            }
        }
        for (i, batch_task) in params.tasks.iter().enumerate() {
            if let Some(ref deps) = batch_task.depends_on {
                let mut seen = std::collections::HashSet::new();
                for &dep_idx in deps {
                    if dep_idx >= i {
                        return format!(
                            "Error: task[{}] '{}' has depends_on index {} which is >= its own index {}. Only backward references allowed.",
                            i, batch_task.title, dep_idx, i
                        );
                    }
                    if !seen.insert(dep_idx) {
                        return format!(
                            "Error: task[{}] '{}' has duplicate depends_on index {}.",
                            i, batch_task.title, dep_idx
                        );
                    }
                }
            }
        }

        let mut db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        // Validate parent epics and ids of existing dependencies
        let batch_parent = params.parent_id.clone().filter(|p| !p.trim().is_empty());
        for (i, batch_task) in params.tasks.iter().enumerate() {
            let parent = batch_task
                .parent_id
                .clone()
                .filter(|p| !p.trim().is_empty())
                .or_else(|| batch_parent.clone());
            if let Some(ref parent) = parent {
                if let Err(e) = validate_parent_epic(&db, parent) {
                    return format!("task[{}] '{}': {}", i, batch_task.title, e);
                }
            }
            for dep_id in batch_task.depends_on_ids.iter().flatten() {
                match db.get_task(dep_id) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        return format!(
                            "Error: task[{}] '{}' depends on a task that does not exist: {}",
                            i, batch_task.title, dep_id
                        )
                    }
                    Err(e) => return format!("Error checking depends_on_ids: {}", e),
                }
            }
        }

        // Each task's repository: its own, else the batch's, else its epic's.
        let workspace = self.workspace_for(params.project_id.as_deref());
        let mut repos: Vec<Option<String>> = Vec::with_capacity(params.tasks.len());
        for (i, batch_task) in params.tasks.iter().enumerate() {
            let parent = batch_task
                .parent_id
                .clone()
                .filter(|p| !p.trim().is_empty())
                .or_else(|| batch_parent.clone());
            let given = batch_task
                .repo
                .clone()
                .or_else(|| params.repo.clone())
                .or_else(|| {
                    parent
                        .as_deref()
                        .and_then(|p| db.get_task(p).ok().flatten())
                        .and_then(|epic| epic.repo_path)
                        .filter(|_| workspace.is_some())
                });
            match crate::workspace::resolve_task_repo(workspace.as_ref(), given.as_deref(), false)
            {
                Ok(r) => repos.push(r),
                Err(e) => return format!("task[{}] '{}': {}", i, batch_task.title, e),
            }
        }

        // Each task's profile: its own, else the batch's.
        let mut profiles: Vec<Option<String>> = Vec::with_capacity(params.tasks.len());
        for (i, batch_task) in params.tasks.iter().enumerate() {
            let given = batch_task.profile.as_deref().or(params.profile.as_deref());
            match self.resolve_profile_param(params.project_id.as_deref(), given) {
                Ok(p) => profiles.push(p),
                Err(e) => return format!("task[{}] '{}': {}", i, batch_task.title, e),
            }
        }

        let (default_agent, default_plugin) =
            self.config_defaults_for(params.project_id.as_deref());
        let project_name = self.project_name_for(params.project_id.as_deref());

        // Pass 2: Create all tasks, collect IDs
        let mut created_tasks: Vec<Task> = Vec::with_capacity(params.tasks.len());
        for (i, (batch_task, repo_path)) in params.tasks.iter().zip(repos).enumerate() {
            let mut task = Task::new(&batch_task.title, &default_agent, &project_name);
            // Tasks created in the same millisecond would share a position;
            // offsetting by index keeps the batch in the order it was given.
            if let Some(first) = created_tasks.first() {
                task.position = first.position + i as i64;
            }
            task.priority = priorities[i];
            task.repo_path = repo_path;
            task.profile = profiles[i].clone();
            task.description = batch_task.description.clone();
            task.plugin = batch_task.plugin.clone().or_else(|| default_plugin.clone());
            task.base_branch = batch_task.base_branch.clone();
            task.parent_id = batch_task
                .parent_id
                .clone()
                .filter(|p| !p.trim().is_empty())
                .or_else(|| batch_parent.clone());
            created_tasks.push(task);
        }

        // Pass 3: Resolve index-based deps to real task IDs
        for (i, batch_task) in params.tasks.iter().enumerate() {
            let mut dep_ids: Vec<String> = batch_task
                .depends_on
                .iter()
                .flatten()
                .map(|&idx| created_tasks[idx].id.clone())
                .collect();
            for id in batch_task.depends_on_ids.iter().flatten() {
                if !dep_ids.contains(id) {
                    dep_ids.push(id.clone());
                }
            }
            if !dep_ids.is_empty() {
                created_tasks[i].referenced_tasks = Some(dep_ids.join(","));
            }
        }

        // Insert all tasks atomically — on any failure none are committed
        if let Err(e) = db.create_tasks_batch(&created_tasks) {
            return format!("Error creating tasks: {}", e);
        }

        let results: Vec<BatchTaskResponse> = created_tasks
            .iter()
            .enumerate()
            .map(|(i, task)| BatchTaskResponse {
                index: i,
                id: task.id.clone(),
                title: task.title.clone(),
            })
            .collect();

        let response = CreateTasksBatchResponse {
            count: results.len(),
            created: results,
        };
        serde_json::to_string_pretty(&response)
            .unwrap_or_else(|e| format!("Error serializing: {}", e))
    }

    #[tool(
        description = "Update a backlog task's fields. Only tasks in Backlog status can be updated, except priority, which may change in any status. All fields are optional — only provided fields are changed. In global mode, project_id is required — call list_projects first."
    )]
    fn update_task(&self, Parameters(params): Parameters<UpdateTaskParams>) -> String {
        tracing::info!(tool = "update_task", task_id = %params.task_id, "MCP tool called");
        let db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        let mut task = match db.get_task(&params.task_id) {
            Ok(Some(t)) => t,
            Ok(None) => return format!("Task not found: {}", params.task_id),
            Err(e) => return format!("Error getting task: {}", e),
        };

        let priority = match parse_priority(params.priority.as_deref()) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let content_changed = params.title.is_some()
            || params.description.is_some()
            || params.plugin.is_some()
            || params.referenced_tasks.is_some()
            || params.base_branch.is_some()
            || params.parent_id.is_some()
            || params.repo.is_some()
            || params.profile.is_some();

        if task.status != TaskStatus::Backlog {
            // Priority is ordering, not content: it may change in any column.
            if let (Some(priority), false) = (priority, content_changed) {
                return match db.set_priority(&task.id, priority) {
                    Ok(()) => serde_json::to_string_pretty(&UpdateTaskResponse {
                        id: task.id,
                        title: task.title,
                        updated_fields: vec!["priority".to_string()],
                    })
                    .unwrap_or_else(|e| format!("Error serializing: {}", e)),
                    Err(e) => format!("Error updating task: {}", e),
                };
            }
            return format!(
                "Error: can only update Backlog tasks (priority alone may change in any status). Task '{}' is in {} status.",
                task.title,
                task.status.as_str()
            );
        }

        let mut updated_fields = Vec::new();

        if let Some(priority) = priority {
            task.priority = priority;
            updated_fields.push("priority".to_string());
        }

        if let Some(title) = params.title {
            task.title = title;
            updated_fields.push("title".to_string());
        }
        if let Some(description) = params.description {
            task.description = Some(description);
            updated_fields.push("description".to_string());
        }
        if let Some(plugin) = params.plugin {
            task.plugin = Some(plugin);
            updated_fields.push("plugin".to_string());
        }
        if let Some(ref refs) = params.referenced_tasks {
            // Validate referenced task IDs exist
            for ref_id in refs.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                match db.get_task(ref_id) {
                    Ok(Some(_)) => {}
                    Ok(None) => return format!("Error: referenced task not found: {}", ref_id),
                    Err(e) => return format!("Error checking referenced task: {}", e),
                }
            }
            task.referenced_tasks = Some(refs.clone());
            updated_fields.push("referenced_tasks".to_string());
        }
        if let Some(base_branch) = params.base_branch {
            task.base_branch = Some(base_branch);
            updated_fields.push("base_branch".to_string());
        }
        if let Some(parent) = params.parent_id {
            let parent = parent.trim().to_string();
            if parent.is_empty() {
                task.parent_id = None;
            } else {
                if task.is_epic() {
                    return "Error: an epic cannot have a parent epic".to_string();
                }
                if parent == task.id {
                    return "Error: a task cannot be its own parent".to_string();
                }
                if let Err(e) = validate_parent_epic(&db, &parent) {
                    return e;
                }
                task.parent_id = Some(parent);
            }
            updated_fields.push("parent_id".to_string());
        }
        if let Some(repo) = params.repo {
            // A worktree already cut from one repository cannot move to another.
            if task.worktree_path.is_some() || task.session_name.is_some() {
                return format!(
                    "Error: task '{}' already has a session; its repo can no longer change",
                    task.title
                );
            }
            let workspace = self.workspace_for(params.project_id.as_deref());
            match crate::workspace::resolve_task_repo(
                workspace.as_ref(),
                Some(&repo),
                task.is_epic(),
            ) {
                Ok(r) => task.repo_path = r,
                Err(e) => return e,
            }
            updated_fields.push("repo".to_string());
        }
        if let Some(profile) = params.profile {
            // An agent resumes from its profile's session store: a session
            // started under one profile cannot move to another.
            if task.session_name.is_some() {
                return format!(
                    "Error: task '{}' already has a session; its profile can no longer change",
                    task.title
                );
            }
            match self.resolve_profile_param(params.project_id.as_deref(), Some(&profile)) {
                Ok(p) => task.profile = p,
                Err(e) => return e,
            }
            updated_fields.push("profile".to_string());
        }

        if updated_fields.is_empty() {
            return "No fields to update".to_string();
        }

        // `update_task` never writes priority (see `Database::set_priority`).
        let written = db.update_task(&task).and_then(|()| match priority {
            Some(p) => db.set_priority(&task.id, p),
            None => Ok(()),
        });
        match written {
            Ok(()) => {
                let response = UpdateTaskResponse {
                    id: task.id,
                    title: task.title,
                    updated_fields,
                };
                serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|e| format!("Error serializing: {}", e))
            }
            Err(e) => format!("Error updating task: {}", e),
        }
    }

    #[tool(
        description = "Delete a task. Only tasks in Backlog status can be deleted. In global mode, project_id is required — call list_projects first."
    )]
    fn delete_task(&self, Parameters(params): Parameters<DeleteTaskParams>) -> String {
        tracing::info!(tool = "delete_task", task_id = %params.task_id, "MCP tool called");
        let db = match self.open_project_db_for(params.project_id.as_deref()) {
            Ok(db) => db,
            Err(e) => return e,
        };

        let task = match db.get_task(&params.task_id) {
            Ok(Some(t)) => t,
            Ok(None) => return format!("Task not found: {}", params.task_id),
            Err(e) => return format!("Error getting task: {}", e),
        };

        if task.status != TaskStatus::Backlog {
            return format!(
                "Error: can only delete Backlog tasks. Task '{}' is in {} status.",
                task.title,
                task.status.as_str()
            );
        }

        // An epic's children outlive it, as plain tasks.
        if task.is_epic() {
            if let Err(e) = db.detach_children(&task.id) {
                return format!("Error detaching the epic's children: {}", e);
            }
        }
        match db.delete_task(&params.task_id) {
            Ok(()) => {
                let response = DeleteTaskResponse {
                    id: task.id,
                    title: task.title,
                    message: "Task deleted".to_string(),
                };
                serde_json::to_string_pretty(&response)
                    .unwrap_or_else(|e| format!("Error serializing: {}", e))
            }
            Err(e) => format!("Error deleting task: {}", e),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AgtxMcpServer {
    fn get_info(&self) -> ServerInfo {
        let instructions = match &self.mode {
            ServerMode::Global =>
                "agtx MCP server (global mode) — control the terminal kanban board for coding agents. \
                 IMPORTANT: always call list_projects first to get the project_id for your target project, \
                 then pass it to every other tool call. \
                 Use list_tasks to see tasks, create_task or create_tasks_batch to add new tasks \
                 (with optional dependency wiring via referenced_tasks), update_task to modify backlog \
                 task fields, move_task to transition tasks between phases, get_transition_status to \
                 check if a transition completed, and delete_task to remove backlog tasks. \
                 To supervise the board, call wait_for_board_change in a loop rather than sleeping \
                 and re-listing: it returns only what changed.",
            ServerMode::Project(_) =>
                "agtx MCP server — control the terminal kanban board for coding agents. \
                 Use list_tasks to see current tasks, create_task or create_tasks_batch to add new tasks \
                 (with optional dependency wiring via referenced_tasks), update_task to modify backlog \
                 task fields, move_task to transition tasks between phases, get_transition_status to \
                 check if a transition completed, and delete_task to remove backlog tasks. \
                 To supervise the board, call wait_for_board_change in a loop rather than sleeping \
                 and re-listing: it returns only what changed.",
        };
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(instructions)
    }
}

pub async fn serve(project_path: Option<PathBuf>) -> anyhow::Result<()> {
    let mode = match project_path {
        Some(path) => {
            // Validate project DB can be opened
            Database::open_project(&path)?;
            ServerMode::Project(path)
        }
        None => {
            // Global mode — validate global DB can be opened
            Database::open_global()?;
            ServerMode::Global
        }
    };

    let server = AgtxMcpServer::new(mode);
    let service = server.serve(filtered_stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Buffer size for the in-memory pipes bridging real stdio to rmcp.
const PIPE_BUF: usize = 64 * 1024;

/// stdio for rmcp, with pre-handshake requests answered instead of fatal.
///
/// rmcp aborts if the first message is not `initialize`, which Antigravity CLI
/// triggers by probing with `server/discover` first. See `prehandshake` for the
/// full story. Returns a (reader, writer) pair rmcp can serve on; two background
/// tasks pump real stdin/stdout through it.
fn filtered_stdio() -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
    use crate::mcp::prehandshake::{HandshakeFilter, PreInitAction};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Mutex;

    // client → us → rmcp
    let (mut to_rmcp, rmcp_reader) = tokio::io::duplex(PIPE_BUF);
    // rmcp → us → client
    let (rmcp_writer, mut from_rmcp) = tokio::io::duplex(PIPE_BUF);

    // Both the filter (error replies) and rmcp (real responses) write to stdout.
    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));

    // Pump 1: real stdin → filter → rmcp.
    let filter_stdout = stdout.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut filter = HandshakeFilter::new();
        while let Ok(Some(line)) = lines.next_line().await {
            match filter.next(&line) {
                PreInitAction::Forward => {
                    if to_rmcp.write_all(line.as_bytes()).await.is_err()
                        || to_rmcp.write_all(b"\n").await.is_err()
                        || to_rmcp.flush().await.is_err()
                    {
                        break;
                    }
                }
                PreInitAction::Reject(response) => {
                    let mut out = filter_stdout.lock().await;
                    if out.write_all(response.as_bytes()).await.is_err()
                        || out.write_all(b"\n").await.is_err()
                        || out.flush().await.is_err()
                    {
                        break;
                    }
                    tracing::debug!(
                        "answered pre-handshake request with method-not-found: {}",
                        line
                    );
                }
                PreInitAction::Drop => {
                    tracing::debug!("dropped pre-handshake notification: {}", line);
                }
            }
        }
        // EOF on stdin — closing our end shuts rmcp down cleanly.
        drop(to_rmcp);
    });

    // Pump 2: rmcp → real stdout.
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            let n = match tokio::io::AsyncReadExt::read(&mut from_rmcp, &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let mut out = stdout.lock().await;
            if out.write_all(&buf[..n]).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });

    (rmcp_reader, rmcp_writer)
}

/// `Ok(Some(name))` when `name` is a profile defined in `config`, else an
/// error naming the defined ones.
fn validate_profile(
    config: &crate::config::MergedConfig,
    name: &str,
) -> Result<Option<String>, String> {
    if config.has_profile(name) {
        return Ok(Some(name.to_string()));
    }
    let defined = config.profile_names();
    Err(format!(
        "Error: unknown profile '{}'. Defined profiles: {} (add [profiles.<name>] to the global config)",
        name,
        if defined.is_empty() {
            "none".to_string()
        } else {
            defined.join(", ")
        }
    ))
}

#[cfg(test)]
mod epic_tests {
    use super::*;

    #[test]
    fn kind_parses_task_and_epic_and_refuses_anything_else() {
        assert_eq!(parse_kind(None).unwrap(), TaskKind::Task);
        assert_eq!(parse_kind(Some("task")).unwrap(), TaskKind::Task);
        assert_eq!(parse_kind(Some("epic")).unwrap(), TaskKind::Epic);
        assert!(parse_kind(Some("story")).is_err());
    }

    #[test]
    #[cfg(feature = "test-mocks")]
    fn a_parent_must_be_an_open_epic() {
        let db = Database::open_in_memory_project().unwrap();
        let mut epic = Task::new("E", "claude", "p");
        epic.kind = TaskKind::Epic;
        let plain = Task::new("plain", "claude", "p");
        let mut closed = Task::new("closed", "claude", "p");
        closed.kind = TaskKind::Epic;
        closed.status = TaskStatus::Done;
        for t in [&epic, &plain, &closed] {
            db.create_task(t).unwrap();
        }

        assert!(validate_parent_epic(&db, &epic.id).is_ok());
        assert!(validate_parent_epic(&db, &plain.id)
            .unwrap_err()
            .contains("not an epic"));
        assert!(validate_parent_epic(&db, &closed.id)
            .unwrap_err()
            .contains("closed"));
        assert!(validate_parent_epic(&db, "missing")
            .unwrap_err()
            .contains("not found"));
    }
    /// A workspace on disk with two repositories, `api` and `web`.
    fn workspace_with_two_repos() -> tempfile::TempDir {
        let ws = tempfile::tempdir().unwrap();
        for repo in ["api", "web"] {
            let dir = ws.path().join(repo);
            std::fs::create_dir_all(&dir).unwrap();
            let ok = Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }
        std::fs::create_dir_all(ws.path().join(".agtx")).unwrap();
        std::fs::write(ws.path().join(".agtx/config.toml"), "workspace = true\n").unwrap();
        ws
    }

    /// An archived task is off every board read — `list_tasks`, filtered or
    /// not, and the board poll behind `wait_for_board_change` — and still
    /// readable by id, where it says it is archived.
    #[test]
    fn archived_tasks_leave_board_reads_but_not_get_task() {
        let _data = crate::test_support::redirect_data_dir();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server = AgtxMcpServer::new(ServerMode::Project(root.clone()));

        let mut db = Database::open_project(&root).unwrap();
        let mut gone = Task::new("Archived one", "claude", "p");
        db.create_task(&gone).unwrap();
        gone.status = TaskStatus::Done;
        db.update_task(&gone).unwrap();
        let mut kept = Task::new("Still here", "claude", "p");
        db.create_task(&kept).unwrap();
        kept.status = TaskStatus::Done;
        db.update_task(&kept).unwrap();
        assert_eq!(db.archive_tasks(std::slice::from_ref(&gone.id)).unwrap(), 1);

        let list = |status: Option<&str>| {
            server.list_tasks(Parameters(
                serde_json::from_value(serde_json::json!({ "status": status })).unwrap(),
            ))
        };
        for out in [list(None), list(Some("done"))] {
            assert!(out.contains(&kept.id), "{out}");
            assert!(!out.contains(&gone.id), "{out}");
        }

        let poll = server.poll_board(None, "test").unwrap();
        let ids: Vec<&str> = poll.snapshot.iter().map(|(t, _)| t.id.as_str()).collect();
        assert_eq!(ids, vec![kept.id.as_str()]);

        let get = |id: &str| {
            server.get_task(Parameters(
                serde_json::from_value(serde_json::json!({ "task_id": id })).unwrap(),
            ))
        };
        assert!(get(&gone.id).contains("\"archived\": true"), "{}", get(&gone.id));
        assert!(!get(&kept.id).contains("archived"), "{}", get(&kept.id));
    }

    fn batch(value: serde_json::Value) -> Parameters<CreateTasksBatchParams> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    /// The split skill's call, end to end through the tool: children of one
    /// epic land in different repositories of the workspace, a dependency
    /// crosses repositories, and a child with no repo falls back to its epic's.
    #[test]
    fn a_split_creates_children_across_repositories_with_cross_repo_deps() {
        let _data = crate::test_support::redirect_data_dir();
        let ws = workspace_with_two_repos();
        let root = ws.path().canonicalize().unwrap();
        let server = AgtxMcpServer::new(ServerMode::Project(root.clone()));

        let db = Database::open_project(&root).unwrap();
        let mut repo_epic = Task::new("Auth", "claude", "ws");
        repo_epic.kind = TaskKind::Epic;
        repo_epic.repo_path = Some("web".to_string());
        db.create_task(&repo_epic).unwrap();
        let mut spanning = Task::new("Billing", "claude", "ws");
        spanning.kind = TaskKind::Epic;
        db.create_task(&spanning).unwrap();

        let out = server.create_tasks_batch(batch(serde_json::json!({
            "parent_id": repo_epic.id,
            "tasks": [
                { "title": "Login endpoint", "repo": "api" },
                { "title": "Login form", "depends_on": [0] },
            ]
        })));
        assert!(!out.starts_with("Error") && !out.contains("task["), "{out}");

        let children = db.get_children(&repo_epic.id).unwrap();
        let endpoint = children
            .iter()
            .find(|t| t.title == "Login endpoint")
            .unwrap();
        let form = children.iter().find(|t| t.title == "Login form").unwrap();
        assert_eq!(endpoint.repo_path.as_deref(), Some("api"));
        // No repo of its own: the repo epic's.
        assert_eq!(form.repo_path.as_deref(), Some("web"));
        // The dependency crosses repositories; one board, so it is just an id.
        assert_eq!(form.referenced_tasks.as_deref(), Some(endpoint.id.as_str()));
        assert!(!db.deps_satisfied(form));

        // A child of a workspace-spanning epic must name its repository.
        let out = server.create_tasks_batch(batch(serde_json::json!({
            "parent_id": spanning.id,
            "tasks": [{ "title": "Invoices" }]
        })));
        assert!(out.contains("list_repos"), "{out}");
        // ...and an unknown one is refused.
        let out = server.create_tasks_batch(batch(serde_json::json!({
            "parent_id": spanning.id,
            "tasks": [{ "title": "Invoices", "repo": "nope" }]
        })));
        assert!(out.contains("task[0]"), "{out}");
        assert!(db.get_children(&spanning.id).unwrap().is_empty());
    }

    fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).unwrap())
    }

    /// Priority through every MCP writer and reader: create, batch, update
    /// (any status for a priority-only change), list order, and get_task's
    /// dependents.
    #[test]
    fn priority_and_dependents_through_the_tools() {
        let _data = crate::test_support::redirect_data_dir();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        let server = AgtxMcpServer::new(ServerMode::Project(root.clone()));
        let db = Database::open_project(&root).unwrap();

        let out = server.create_task(params(serde_json::json!({
            "title": "Bad", "priority": "p0"
        })));
        assert!(out.contains("unknown priority"), "{out}");

        let out = server.create_task(params(serde_json::json!({ "title": "Base" })));
        let base: serde_json::Value = serde_json::from_str(&out).unwrap();
        let base_id = base["id"].as_str().unwrap().to_string();

        let out = server.create_tasks_batch(params(serde_json::json!({
            "tasks": [
                { "title": "First", "depends_on_ids": [base_id] },
                { "title": "Second", "priority": "urgent" },
                { "title": "Third" },
            ]
        })));
        assert!(!out.starts_with("Error") && !out.contains("task["), "{out}");

        let order: Vec<String> = db
            .get_all_tasks()
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(order, vec!["Second", "Base", "First", "Third"]);

        let listing = server.list_tasks(params(serde_json::json!({})));
        let v: serde_json::Value = serde_json::from_str(&listing).unwrap();
        assert_eq!(v["tasks"][0]["title"], "Second");
        assert_eq!(v["tasks"][0]["priority"], "urgent");
        assert!(v["tasks"][1].get("priority").is_none());

        let detail = server.get_task(params(serde_json::json!({ "task_id": base_id })));
        let v: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(v["priority"], "none");
        assert_eq!(v["dependents"][0]["title"], "First");

        // Out of Backlog: priority alone is allowed, content is not.
        let mut running = db.get_task(&base_id).unwrap().unwrap();
        running.status = TaskStatus::Running;
        db.update_task(&running).unwrap();
        let out = server.update_task(params(serde_json::json!({
            "task_id": base_id, "priority": "high"
        })));
        assert!(out.contains("priority") && !out.starts_with("Error"), "{out}");
        assert_eq!(
            db.get_task(&base_id).unwrap().unwrap().priority,
            crate::db::TaskPriority::High
        );
        let out = server.update_task(params(serde_json::json!({
            "task_id": base_id, "priority": "low", "title": "Renamed"
        })));
        assert!(out.starts_with("Error"), "{out}");
        assert_eq!(db.get_task(&base_id).unwrap().unwrap().title, "Base");
    }

    #[test]
    fn validate_profile_accepts_defined_names_only() {
        let global: GlobalConfig =
            toml::from_str("[profiles.work]\nclaude = \"/c\"\n[profiles.home]\nclaude = \"/h\"\n")
                .unwrap();
        let config = crate::config::MergedConfig::merge(&global, &ProjectConfig::default());
        assert_eq!(validate_profile(&config, "work"), Ok(Some("work".to_string())));
        let err = validate_profile(&config, "nope").unwrap_err();
        assert!(err.contains("home, work"), "{err}");
        let none = crate::config::MergedConfig::merge(
            &GlobalConfig::default(),
            &ProjectConfig::default(),
        );
        assert!(validate_profile(&none, "work").unwrap_err().contains("none"));
    }

    /// The tool-level rules that hold whatever the global config defines: an
    /// unknown name is refused everywhere, an empty one clears, and a task with
    /// a session cannot change profile.
    #[test]
    fn profile_through_the_tools() {
        let _data = crate::test_support::redirect_data_dir();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        let server = AgtxMcpServer::new(ServerMode::Project(root.clone()));
        let db = Database::open_project(&root).unwrap();
        let unknown = "agtx-test-no-such-profile";

        let out = server.create_task(params(serde_json::json!({
            "title": "t", "profile": unknown
        })));
        assert!(out.contains("unknown profile"), "{out}");
        let out = server.create_tasks_batch(params(serde_json::json!({
            "profile": unknown, "tasks": [{ "title": "b" }]
        })));
        assert!(out.contains("task[0]") && out.contains("unknown profile"), "{out}");

        let out = server.create_task(params(serde_json::json!({ "title": "t", "profile": "" })));
        assert!(!out.starts_with("Error"), "{out}");
        let task = db
            .get_all_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.title == "t")
            .unwrap();
        assert_eq!(task.profile, None);

        let out = server.update_task(params(serde_json::json!({
            "task_id": task.id, "profile": unknown
        })));
        assert!(out.contains("unknown profile"), "{out}");

        let mut started = task.clone();
        started.session_name = Some("proj:task-t".to_string());
        db.update_task(&started).unwrap();
        let out = server.update_task(params(serde_json::json!({
            "task_id": task.id, "profile": ""
        })));
        assert!(out.contains("can no longer change"), "{out}");
    }
}
