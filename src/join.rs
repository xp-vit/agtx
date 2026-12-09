//! Joining a standalone project into a workspace.
//!
//! A repository that was its own agtx project keeps its own board until the
//! user joins it into a workspace that lists it (`agtx join <workspace>`, or
//! `J` on the repository's sidebar row). A join is one-way:
//!
//! - every task row moves from the repository's DB into the workspace's, with
//!   `repo_path`, `project_id` and the tmux session part of `session_name`
//!   rewritten. Ids stay, so `parent_id` and `referenced_tasks` stay valid;
//! - worktrees stay where they are — a workspace task's worktree lives under
//!   its repository, exactly where the standalone board put it;
//! - `transition_requests`, `task_runtime` and `notifications` are not carried
//!   over — they describe a board session, not the work;
//! - the repository's row in `index.db` records `joined_into`. Every way of
//!   opening the repository's board resolves through `joined_redirect` to the
//!   workspace instead. The repository's own DB is left as it was.
//!
//! A join is refused while the repository's own board is open, or while any
//! of its tasks has a live tmux window: that window's agent holds an MCP
//! server bound to the repository's DB, and moving the window would not move
//! that process.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::db::{Database, Task, TaskStatus};
use crate::tmux::TmuxOperations;
use crate::workspace::{RepoEntry, Workspace};

/// How long a board's heartbeat counts as "open". Matches the MCP server's.
const TUI_LIVE_WINDOW: chrono::Duration = chrono::Duration::seconds(6);

/// What a finished join did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinReport {
    /// The repository, relative to the workspace — what its tasks now store.
    pub rel: String,
    pub moved: usize,
    /// Things that still work but may surprise: a task whose plugin the
    /// workspace cannot find, for one.
    pub warnings: Vec<String>,
}

/// Everything checked before a join writes anything.
#[derive(Debug, Clone)]
pub struct JoinCheck {
    pub workspace_root: PathBuf,
    pub workspace_name: String,
    pub repo: RepoEntry,
    pub repo_root: PathBuf,
}

/// The board name agtx derives from a root: its directory name. The tmux
/// session is `safe_session_name` of it, so a join and an opened board agree.
pub fn board_name(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Rewrite a standalone board's tasks for the workspace: `repo_path` is the
/// repository (a standalone epic becomes a repo epic — it has a real worktree
/// there), `project_id` the workspace's name, and the session part of
/// `session_name` the workspace's tmux session. Everything else — ids,
/// timestamps, worktree, branch, PR, epic links, dependencies — is kept.
pub fn rewrite_for_workspace(
    tasks: Vec<Task>,
    rel: &str,
    workspace_name: &str,
    workspace_session: &str,
) -> Vec<Task> {
    tasks
        .into_iter()
        .map(|mut task| {
            task.repo_path = Some(rel.to_string());
            task.project_id = workspace_name.to_string();
            task.session_name = task.session_name.map(|s| match s.split_once(':') {
                Some((_, window)) => format!("{workspace_session}:{window}"),
                None => s,
            });
            task
        })
        .collect()
}

/// Validate a join of the repository at `repo_root` into the workspace at
/// `workspace_root`, without writing anything. Both paths canonical.
pub fn check_join(
    workspace_root: &Path,
    repo_root: &Path,
    global: &Database,
    source: &Database,
    tmux: &dyn TmuxOperations,
) -> Result<JoinCheck> {
    let ws = Workspace::load(workspace_root).with_context(|| {
        format!(
            "{} is not a workspace (its .agtx/config.toml must say workspace = true)",
            workspace_root.display()
        )
    })?;
    let repo = ws
        .repos
        .iter()
        .find(|r| same_path(&r.root, repo_root))
        .cloned()
        .with_context(|| {
            format!(
                "{} is not a repository of the workspace {} — add it to `repos` in {}",
                repo_root.display(),
                workspace_root.display(),
                workspace_root.join(".agtx/config.toml").display()
            )
        })?;

    let repo_key = repo_root.to_string_lossy();
    let project = global.get_project_by_path(&repo_key)?.with_context(|| {
        format!(
            "{} has no agtx board of its own — nothing to join",
            repo_key
        )
    })?;
    if let Some(ws_path) = project.joined_into {
        bail!("{} is already joined into {}", repo_key, ws_path);
    }
    if global.tui_is_live(&repo_key, TUI_LIVE_WINDOW)? {
        bail!(
            "an agtx board is open on {} — close it, then join",
            repo_key
        );
    }

    let live: Vec<String> = source
        .get_all_tasks()?
        .into_iter()
        .filter(|t| t.status != TaskStatus::Done)
        .filter(|t| {
            t.session_name
                .as_deref()
                .is_some_and(|s| tmux.window_exists(s).unwrap_or(false))
        })
        .map(|t| format!("\"{}\"", t.title))
        .collect();
    if !live.is_empty() {
        bail!(
            "these tasks still have a live tmux window — close them first: {}",
            live.join(", ")
        );
    }

    Ok(JoinCheck {
        workspace_name: board_name(workspace_root),
        workspace_root: workspace_root.to_path_buf(),
        repo,
        repo_root: repo_root.to_path_buf(),
    })
}

/// Join the repository at `repo_root` into the workspace at `workspace_root`:
/// `check_join`, then move every task and mark the repository joined.
///
/// `source` is the repository's board DB, `target` the workspace's. The import
/// is one transaction; if marking the repository then fails, the imported rows
/// are deleted again so no task is left on two boards.
pub fn join_repo(
    workspace_root: &Path,
    repo_root: &Path,
    global: &Database,
    source: &Database,
    target: &mut Database,
    tmux: &dyn TmuxOperations,
) -> Result<JoinReport> {
    let check = check_join(workspace_root, repo_root, global, source, tmux)?;
    let session = crate::tmux::safe_session_name(&check.workspace_name);
    let tasks = rewrite_for_workspace(
        source.get_all_tasks()?,
        &check.repo.rel,
        &check.workspace_name,
        &session,
    );
    let warnings = plugin_warnings(&tasks, workspace_root);

    target
        .import_tasks(&tasks)
        .context("copying the repository's tasks onto the workspace board")?;
    if let Err(e) = global.mark_project_joined(
        &repo_root.to_string_lossy(),
        &workspace_root.to_string_lossy(),
    ) {
        let ids: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();
        if let Err(undo) = target.delete_tasks(&ids) {
            tracing::error!(error = %undo, "join: could not undo the task import");
        }
        return Err(e.context("recording the join in the project index"));
    }
    tracing::info!(
        repo = %repo_root.display(),
        workspace = %workspace_root.display(),
        moved = tasks.len(),
        "Joined a standalone project into a workspace"
    );
    Ok(JoinReport {
        rel: check.repo.rel,
        moved: tasks.len(),
        warnings,
    })
}

/// A task whose plugin the workspace cannot resolve: it lived in the
/// repository's own `.agtx/plugins/`, which a workspace board does not read.
fn plugin_warnings(tasks: &[Task], workspace_root: &Path) -> Vec<String> {
    let mut names: Vec<&str> = tasks
        .iter()
        .filter(|t| t.status != TaskStatus::Done)
        .filter_map(|t| t.plugin.as_deref())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter(|name| {
            crate::config::WorkflowPlugin::load(name, Some(workspace_root)).is_err()
                && crate::skills::load_bundled_plugin(name).is_none()
        })
        .map(|name| {
            format!(
                "plugin \"{name}\" is not available to the workspace — copy it to {} or switch those tasks' plugin",
                workspace_root.join(".agtx/plugins").join(name).display()
            )
        })
        .collect()
}

/// Where the board at `path` lives now: `Some((workspace, rel))` when `path`
/// was joined into a workspace that still lists it. A join whose workspace is
/// gone (config removed, repository dropped from `repos`) resolves to `None`
/// with a warning, so the repository's own board — the pre-join copy — stays
/// reachable rather than nothing opening at all.
pub fn joined_redirect(global: &Database, path: &Path) -> Option<(PathBuf, String)> {
    let project = global
        .get_project_by_path(&path.to_string_lossy())
        .ok()
        .flatten()?;
    let ws_root = PathBuf::from(project.joined_into?);
    let rel = Workspace::load(&ws_root).and_then(|ws| {
        ws.repos
            .iter()
            .find(|r| same_path(&r.root, path))
            .map(|r| r.rel.clone())
    });
    match rel {
        Some(rel) => Some((ws_root, rel)),
        None => {
            tracing::warn!(
                repo = %path.display(),
                workspace = %ws_root.display(),
                "Joined into a workspace that no longer lists it — opening its own board"
            );
            None
        }
    }
}

/// `joined_redirect` with its own index handle, for an entry point that has
/// none open. Any failure to read the index is "not joined".
pub fn joined_redirect_from_index(path: &Path) -> Option<(PathBuf, String)> {
    let global = Database::open_global().ok()?;
    joined_redirect(&global, path)
}

/// Whether two paths name the same directory, comparing canonical forms when
/// both exist.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}
