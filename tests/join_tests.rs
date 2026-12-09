//! Joining a standalone project into a workspace (`agtx::join`).
#![cfg(feature = "test-mocks")]

use std::path::{Path, PathBuf};
use std::process::Command;

use agtx::db::{Database, Project, Task, TaskKind, TaskStatus};
use agtx::join::{check_join, join_repo, joined_redirect, rewrite_for_workspace, JoinReport};
use agtx::tmux::MockTmuxOperations;
use tempfile::TempDir;

/// A workspace with repositories `api` and `web`; returns it and its canonical root.
fn workspace() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    for repo in ["api", "web"] {
        let path = dir.path().join(repo);
        std::fs::create_dir_all(&path).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&path)
            .status()
            .unwrap()
            .success());
    }
    std::fs::create_dir_all(dir.path().join(".agtx")).unwrap();
    std::fs::write(dir.path().join(".agtx/config.toml"), "workspace = true\n").unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

/// The index with the repository at `repo` registered as its own project.
fn index_with(repo: &Path) -> Database {
    let global = Database::open_in_memory_global().unwrap();
    global
        .upsert_project(&Project::new("api", repo.to_string_lossy()))
        .unwrap();
    global
}

fn no_windows() -> MockTmuxOperations {
    let mut tmux = MockTmuxOperations::new();
    tmux.expect_window_exists().returning(|_| Ok(false));
    tmux
}

/// A standalone board: an epic, a child in Review with a session, and a
/// Backlog task that depends on the child.
fn standalone_board() -> (Database, Task, Task, Task) {
    let db = Database::open_in_memory_project().unwrap();
    let mut epic = Task::new("Auth", "claude", "api");
    epic.kind = TaskKind::Epic;
    let mut child = Task::new("Login", "claude", "api");
    child.parent_id = Some(epic.id.clone());
    child.status = TaskStatus::Review;
    child.session_name = Some("api:task-1234-login".to_string());
    child.worktree_path = Some("/ws/api/.agtx/worktrees/1234-login".to_string());
    child.branch_name = Some("task/1234-login".to_string());
    child.pr_number = Some(7);
    let mut next = Task::new("Logout", "claude", "api");
    next.referenced_tasks = Some(child.id.clone());
    for t in [&epic, &child, &next] {
        db.create_task(t).unwrap();
    }
    (db, epic, child, next)
}

#[test]
fn rewriting_keeps_identity_and_moves_board_fields() {
    let (_, epic, child, _) = standalone_board();
    let out = rewrite_for_workspace(vec![epic.clone(), child.clone()], "api", "ws", "ws");
    let (e, c) = (&out[0], &out[1]);
    assert_eq!(
        e.repo_path.as_deref(),
        Some("api"),
        "a standalone epic becomes a repo epic"
    );
    assert_eq!(c.repo_path.as_deref(), Some("api"));
    assert_eq!(c.project_id, "ws");
    assert_eq!(c.session_name.as_deref(), Some("ws:task-1234-login"));
    assert_eq!(e.session_name, None);
    assert_eq!(c.id, child.id);
    assert_eq!(c.parent_id, child.parent_id);
    assert_eq!(c.worktree_path, child.worktree_path);
    assert_eq!(c.branch_name, child.branch_name);
    assert_eq!(c.pr_number, child.pr_number);
    assert_eq!(c.created_at, child.created_at);
}

#[test]
fn a_join_moves_every_task_and_marks_the_repository() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    let (source, epic, child, next) = standalone_board();
    let mut target = Database::open_in_memory_project().unwrap();

    let report = join_repo(&ws, &repo, &global, &source, &mut target, &no_windows()).unwrap();
    assert_eq!(
        report,
        JoinReport {
            rel: "api".to_string(),
            moved: 3,
            warnings: vec![]
        }
    );

    let moved = target.get_task(&child.id).unwrap().unwrap();
    assert_eq!(moved.repo_path.as_deref(), Some("api"));
    assert_eq!(moved.parent_id.as_deref(), Some(epic.id.as_str()));
    assert_eq!(moved.status, TaskStatus::Review);
    let session = agtx::tmux::safe_session_name(&agtx::join::board_name(&ws));
    assert_eq!(
        moved.session_name,
        Some(format!("{session}:task-1234-login"))
    );
    // The dependency still resolves on the new board.
    let dependent = target.get_task(&next.id).unwrap().unwrap();
    assert!(target.deps_satisfied(&dependent));
    assert_eq!(target.get_children(&epic.id).unwrap().len(), 1);

    // The repository's own board is untouched; its index row points onward.
    assert_eq!(source.get_all_tasks().unwrap().len(), 3);
    let row = global
        .get_project_by_path(&repo.to_string_lossy())
        .unwrap()
        .unwrap();
    assert_eq!(
        row.joined_into.as_deref(),
        Some(ws.to_string_lossy().as_ref())
    );
    assert_eq!(
        joined_redirect(&global, &repo),
        Some((ws.clone(), "api".to_string()))
    );

    // A second join is refused.
    let err = join_repo(&ws, &repo, &global, &source, &mut target, &no_windows()).unwrap_err();
    assert!(err.to_string().contains("already joined"), "{err}");
}

#[test]
fn reopening_a_joined_project_does_not_clear_the_mark() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    global
        .mark_project_joined(&repo.to_string_lossy(), &ws.to_string_lossy())
        .unwrap();
    global
        .upsert_project(&Project::new("api", repo.to_string_lossy()))
        .unwrap();
    assert!(joined_redirect(&global, &repo).is_some());
}

#[test]
fn a_redirect_to_a_workspace_that_is_gone_falls_back_to_the_repository() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    global
        .mark_project_joined(&repo.to_string_lossy(), &ws.to_string_lossy())
        .unwrap();
    std::fs::write(ws.join(".agtx/config.toml"), "").unwrap();
    assert_eq!(joined_redirect(&global, &repo), None);
    // A project that was never joined has no redirect either.
    assert_eq!(joined_redirect(&global, &ws.join("web")), None);
}

#[test]
fn a_join_is_refused_outside_a_workspace_or_for_a_stranger_repo() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    let source = Database::open_in_memory_project().unwrap();

    let err = check_join(&repo, &repo, &global, &source, &no_windows()).unwrap_err();
    assert!(err.to_string().contains("not a workspace"), "{err}");

    let other = TempDir::new().unwrap();
    let err = check_join(&ws, other.path(), &global, &source, &no_windows()).unwrap_err();
    assert!(err.to_string().contains("add it to `repos`"), "{err}");

    // `web` is in the workspace but was never its own agtx project.
    let err = check_join(&ws, &ws.join("web"), &global, &source, &no_windows()).unwrap_err();
    assert!(err.to_string().contains("nothing to join"), "{err}");
}

#[test]
fn a_join_is_refused_while_the_repositorys_board_is_open() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    global.beat_tui_heartbeat(&repo.to_string_lossy()).unwrap();
    let source = Database::open_in_memory_project().unwrap();
    let err = check_join(&ws, &repo, &global, &source, &no_windows()).unwrap_err();
    assert!(err.to_string().contains("board is open"), "{err}");
}

#[test]
fn a_join_is_refused_while_a_task_window_is_live() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    let (source, _, _, _) = standalone_board();
    let mut target = Database::open_in_memory_project().unwrap();
    let mut tmux = MockTmuxOperations::new();
    tmux.expect_window_exists()
        .returning(|target| Ok(target == "api:task-1234-login"));

    let err = join_repo(&ws, &repo, &global, &source, &mut target, &tmux).unwrap_err();
    assert!(err.to_string().contains("\"Login\""), "{err}");
    assert!(target.get_all_tasks().unwrap().is_empty());
    assert!(joined_redirect(&global, &repo).is_none());
}

#[test]
fn a_join_onto_a_board_that_already_has_one_of_the_ids_writes_nothing() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    let (source, _, child, _) = standalone_board();
    let mut target = Database::open_in_memory_project().unwrap();
    target.create_task(&child).unwrap();

    let err = join_repo(&ws, &repo, &global, &source, &mut target, &no_windows()).unwrap_err();
    assert!(format!("{err:#}").contains(&child.id), "{err:#}");
    assert_eq!(target.get_all_tasks().unwrap().len(), 1);
    assert!(
        joined_redirect(&global, &repo).is_none(),
        "not marked on failure"
    );
}

#[test]
fn a_task_on_a_plugin_the_workspace_cannot_find_is_warned_about() {
    let (_tmp, ws) = workspace();
    let repo = ws.join("api");
    let global = index_with(&repo);
    let source = Database::open_in_memory_project().unwrap();
    let mut custom = Task::new("Custom", "claude", "api");
    custom.plugin = Some("repo-only-plugin".to_string());
    let mut bundled = Task::new("Bundled", "claude", "api");
    bundled.plugin = Some("agtx".to_string());
    source.create_task(&custom).unwrap();
    source.create_task(&bundled).unwrap();
    let mut target = Database::open_in_memory_project().unwrap();

    let report = join_repo(&ws, &repo, &global, &source, &mut target, &no_windows()).unwrap();
    assert_eq!(report.moved, 2);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("repo-only-plugin"));
}

#[test]
fn import_preserves_every_field_and_refuses_taken_ids() {
    let (source, _, child, _) = standalone_board();
    let mut target = Database::open_in_memory_project().unwrap();
    let mut task = source.get_task(&child.id).unwrap().unwrap();
    task.phase_entered_at = Some(chrono::Utc::now());
    task.base_agent = Some("codex".to_string());
    task.escalation_note = Some("note".to_string());
    target.import_tasks(&[task.clone()]).unwrap();
    let back = target.get_task(&task.id).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&back).unwrap(),
        serde_json::to_value(&task).unwrap()
    );

    let fresh = Task::new("Fresh", "claude", "api");
    let err = target
        .import_tasks(&[fresh.clone(), task.clone()])
        .unwrap_err();
    assert!(err.to_string().contains(&task.id), "{err}");
    assert!(
        target.get_task(&fresh.id).unwrap().is_none(),
        "all or nothing"
    );
}
