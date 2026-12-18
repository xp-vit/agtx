//! Task lifecycle on disk and in tmux: creating a task's worktree and window,
//! tearing them down, and the git work around a PR.
//!
//! A child of `app` so it reads the deploy helpers (`write_skills_to_worktree`,
//! `agtx_task_env`, …) without widening their visibility.

use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::agent::hook_status;
use crate::agent::{self, AgentOperations};
use crate::config::WorkflowPlugin;
use crate::db::Task;
use crate::git::{self, GitOperations, GitProviderOperations};
use crate::tmux::TmuxOperations;

use super::{
    agent_trust_home, agtx_task_env, compose_launch_text, ensure_project_tmux_session,
    resolve_skill_command, write_skills_to_worktree,
};

#[derive(Debug)]
pub(super) struct WorktreeSetup {
    pub(super) target: String,
    pub(super) launched_with_prompt: bool,
    pub(super) warning: Option<String>,
}

/// Pre-fetched info about a referenced task for worktree setup (avoids DB access in thread).
#[derive(Debug, Clone)]
pub(super) struct ReferencedTaskInfo {
    pub(super) slug: String,
    pub(super) branch_name: Option<String>,
    pub(super) worktree_path: Option<String>,
    /// The repository the referenced task's branch lives in, when it is not the
    /// referencing task's own (a workspace task in another repository).
    pub(super) repo_root: Option<PathBuf>,
    /// The task's parent epic rather than a dependency. An epic's branch holds
    /// no deliverable, so no diff is taken; its research is what a child needs,
    /// copied to `.agtx/references/{slug}/research.md`.
    pub(super) parent_epic: bool,
}

/// Copies a parent epic's research into a child's `.agtx/references/{slug}/`.
/// Read from the epic's worktree, or from its archive once the worktree is gone.
pub(super) fn copy_epic_research(epic: &ReferencedTaskInfo, project_path: &Path, refs_dir: &Path) {
    let from_worktree = epic
        .worktree_path
        .as_ref()
        .map(|wt| Path::new(wt).join(".agtx").join("research.md"));
    let from_archive = project_path
        .join(".agtx")
        .join("archive")
        .join(&epic.slug)
        .join("research.md");
    let Some(src) = from_worktree
        .into_iter()
        .chain(std::iter::once(from_archive))
        .find(|p| p.is_file())
    else {
        return;
    };
    let dest = refs_dir.join(&epic.slug);
    if std::fs::create_dir_all(&dest).is_ok() {
        let _ = std::fs::copy(&src, dest.join("research.md"));
    }
}

/// Copy files/dirs from worktree back to project root.
/// Used by plugins with `[copy_back]` to sync artifacts after phase completion.
pub(super) fn copy_back_to_project(worktree: &Path, project_root: &Path, entries: &[String]) {
    for entry in entries {
        let src = worktree.join(entry);
        let dst = project_root.join(entry);
        if !src.exists() {
            continue;
        }
        if src.is_dir() {
            let _ = crate::git::copy_dir_recursive(&src, &dst);
        } else {
            // Ensure parent directory exists for nested file paths
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&src, &dst);
        }
    }
}

/// Generate a URL-safe slug from task ID and title
pub(super) fn generate_task_slug(task_id: &str, title: &str) -> String {
    let title_slug: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(30)
        .collect();
    let title_slug = title_slug.trim_matches('-').to_string();

    // Add task ID prefix to ensure uniqueness
    let id_prefix: String = task_id.chars().take(8).collect();
    format!("{}-{}", id_prefix, title_slug)
}

pub(super) fn run_cleanup_script_for_worktree(cleanup_script: Option<&str>, worktree_path: &Path) {
    let Some(script) = cleanup_script else {
        return;
    };
    let script = script.trim();
    if script.is_empty() {
        return;
    }

    tracing::info!(
        script = script,
        worktree = %worktree_path.display(),
        "Executing cleanup_script"
    );

    match git::run_worktree_script(script, worktree_path, &[]) {
        Err(e) => eprintln!("cleanup_script failed to run: {}", e),
        Ok(output) => {
            tracing::debug!(
                stdout = %output.stdout.trim(),
                status = %output.status,
                "cleanup_script finished"
            );
            if !output.status.success() {
                eprintln!(
                    "cleanup_script exited with {}: {}",
                    output.status,
                    output.stderr.trim()
                );
            }
        }
    }
}

/// Background-safe cleanup: archive artifacts, kill tmux window, run cleanup script, remove worktree.
/// Takes owned/cloned values so it can run in a spawned thread.
///
/// `project_path` is the board root (the archive lives there); `repo_root` is
/// the repository the worktree was cut from — the same directory outside a
/// workspace.
#[allow(clippy::too_many_arguments)]
pub(super) fn cleanup_task_resources(
    task_id: &str,
    agent: &str,
    branch_name: &Option<String>,
    session_name: &Option<String>,
    worktree_path: &Option<String>,
    cleanup_script: Option<&str>,
    project_path: &Path,
    repo_root: &Path,
    tmux_ops: &dyn TmuxOperations,
    git_ops: &dyn GitOperations,
) {
    // Drop this worktree from the agent's trust store, before it is removed —
    // `forget` resolves the path, which needs the directory to still exist.
    //
    // Only stores agtx seeds are pruned; a record agtx did not write is not
    // agtx's to delete. Without this the lists grow one dead entry per task
    // forever: the machine this was written on had 19 in antigravity's, 27 in
    // codex's and ~20 in claude's, nearly all pointing at directories that were
    // long gone.
    if let (Some(worktree), Some(home)) = (worktree_path, agent_trust_home()) {
        let _ = agent::trust::forget(agent, Path::new(worktree), &home);
    }

    // Archive artifacts before removing worktree
    if let Some(worktree) = worktree_path {
        let artifacts_dir = Path::new(worktree).join(".agtx");
        if artifacts_dir.exists() {
            let slug = branch_name
                .as_deref()
                .and_then(|b| b.rsplit_once('/').map(|(_, s)| s))
                .unwrap_or(task_id);
            let archive_dir = project_path.join(".agtx").join("archive").join(slug);
            if let Ok(()) = std::fs::create_dir_all(&archive_dir) {
                if let Ok(entries) = std::fs::read_dir(&artifacts_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file() && path.extension().is_some_and(|ext| ext == "md") {
                            let _ = std::fs::copy(&path, archive_dir.join(entry.file_name()));
                        }
                    }
                }
            }
        }
    }

    if let Some(session_name) = session_name {
        // Reap the pane's descendants *before* the window dies. `kill-window`
        // signals the pane's own process group, which misses anything the agent
        // backgrounded into a group of its own — a dev server, a watcher, a
        // `python3 -m http.server`. Those survive, get reparented to init, and
        // keep holding their ports long after the task is Done and its worktree
        // is gone.
        //
        // Order matters and is the whole reason this is not simply a `pkill`
        // afterwards: once the window is killed the parent links are gone and
        // the survivors can no longer be attributed to this task at all.
        reap_task_processes(task_id, session_name, tmux_ops);
        let _ = tmux_ops.kill_window(session_name);
    }
    if let Some(worktree) = worktree_path {
        run_cleanup_script_for_worktree(cleanup_script, Path::new(worktree));
        remove_task_dir(project_path, repo_root, worktree, git_ops);
    }
}

/// Whether `worktree` is a workspace epic's scratch directory rather than a
/// git worktree. Decided by location, so it holds for a task stored long ago.
pub(super) fn is_scratch_dir(board_root: &Path, worktree: &str) -> bool {
    let epics = board_root.join(".agtx").join("epics");
    let path = Path::new(worktree);
    path.starts_with(&epics) && path != epics
}

/// Remove a task's working directory: a scratch directory is plain files and
/// is deleted; anything else is a worktree and goes through `remove_worktree`
/// against the repository it was cut from.
fn remove_task_dir(board_root: &Path, repo_root: &Path, worktree: &str, git_ops: &dyn GitOperations) {
    if is_scratch_dir(board_root, worktree) {
        if let Err(e) = std::fs::remove_dir_all(worktree) {
            tracing::warn!(dir = %worktree, error = %e, "Failed to remove scratch directory");
        }
        return;
    }
    if let Err(e) = git_ops.remove_worktree(repo_root, worktree) {
        tracing::warn!(worktree = %worktree, error = %e, "Failed to remove worktree");
    }
}

/// The paths agtx writes into a worktree, as git exclude patterns.
///
/// Must track the writers in `write_skills_to_worktree`, `write_mcp_config` and
/// `write_hook_config`. Deliberately specific rather than whole dotdirs: a
/// project may keep its own `.claude/` or `.cursor/` content, and only the
/// entries agtx creates are agtx's to hide.
pub(super) const AGTX_WRITTEN_PATHS: &[&str] = &[
    ".agtx/",
    ".mcp.json",
    ".claude/settings.local.json",
    ".claude/commands/agtx/",
    ".gemini/settings.json",
    ".gemini/commands/agtx/",
    ".codex/config.toml",
    ".codex/skills/agtx-*/",
    ".cursor/mcp.json",
    ".cursor/hooks.json",
    ".cursor/skills/agtx-*/",
    ".grok/config.toml",
    ".grok/hooks/agtx.json",
    ".grok/skills/agtx-*/",
    ".agents/mcp_config.json",
    ".agents/hooks.json",
    ".agents/skills/agtx-*/",
    "opencode.json",
    ".opencode/command/agtx-*.md",
    ".opencode/plugins/agtx-status.ts",
    ".github/agents/agtx/",
    ".pi/mcp.json",
    ".pi/skills/agtx-*/",
];

/// True when `dir` is a linked worktree (`git worktree add`), not a main
/// checkout: its git dir differs from the common dir. False on any doubt.
fn is_linked_worktree(dir: &Path) -> bool {
    let Ok(out) = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    match (lines.next(), lines.next()) {
        (Some(git_dir), Some(common)) => {
            let canon = |p: &str| Path::new(p).canonicalize().ok();
            canon(git_dir).is_some() && canon(git_dir) != canon(common)
        }
        _ => false,
    }
}

/// Hide agtx's rewrite of a file the project **tracks** (a `.mcp.json` checked
/// in, say) from git in this worktree, by setting `skip-worktree` on it.
///
/// Exclude patterns cannot do this — they affect untracked files only. Without
/// it the tracked file shows as modified, trips the Done guard, and the phase
/// skills' `git add -A` commits agtx's absolute binary and board paths into the
/// project's history.
///
/// `skip-worktree` is an index bit, and every worktree has its own index, so
/// the user's main checkout and other worktrees are untouched; removing the
/// worktree drops it. Only paths in `AGTX_WRITTEN_PATHS` are ever marked, and
/// never under `.agtx/`: a project tracks its own `.agtx/config.toml` and
/// plugins there, and agtx's writes in `.agtx/` are all untracked files.
///
/// Only in a **linked** worktree. With `skip_worktree` agtx writes into the
/// user's own checkout, and marking a file there would hide the user's later
/// edits to it in the checkout they keep. Best effort: outside a git
/// repository, or on any git failure, nothing happens.
pub(super) fn hide_agtx_edits_to_tracked_files(worktree: &Path) {
    if !is_linked_worktree(worktree) {
        return;
    }
    // As pathspecs: a wildcard pathspec with a trailing `/` matches nothing,
    // and without it `*` also crosses `/`, so `agtx-*` covers the directory.
    let pathspecs: Vec<&str> = AGTX_WRITTEN_PATHS
        .iter()
        .filter(|p| !p.starts_with(".agtx/"))
        .map(|p| p.trim_end_matches('/'))
        .collect();
    let Ok(out) = std::process::Command::new("git")
        .current_dir(worktree)
        .args(["ls-files", "-z", "--"])
        .args(&pathspecs)
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let tracked: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    if tracked.is_empty() {
        return;
    }
    let ok = std::process::Command::new("git")
        .current_dir(worktree)
        .args(["update-index", "--skip-worktree", "--"])
        .args(&tracked)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        tracing::warn!(
            worktree = %worktree.display(),
            files = ?tracked,
            "Could not hide agtx's edits to tracked files from git"
        );
    }
}

/// Undo `hide_agtx_edits_to_tracked_files` before a merge run *inside* the
/// worktree: `git merge` aborts when upstream changed a skip-worktree file.
/// Clears the bit, checks the files out from HEAD (dropping agtx's edit), and
/// removes the deploy marker so the next startup redeploys — and re-hides.
/// Returns the paths it restored. Best effort; failures are logged.
pub(super) fn restore_hidden_agtx_files(worktree: &Path) -> Vec<String> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(worktree)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    let pathspecs: Vec<&str> = AGTX_WRITTEN_PATHS
        .iter()
        .filter(|p| !p.starts_with(".agtx/"))
        .map(|p| p.trim_end_matches('/'))
        .collect();
    let mut args = vec!["ls-files", "-v", "-z", "--"];
    args.extend(&pathspecs);
    let Some(out) = git(&args) else {
        return Vec::new();
    };
    // `ls-files -v` tags a skip-worktree entry `S` (lower-case when also
    // assume-unchanged).
    let hidden: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter_map(|line| {
            let (tag, path) = line.split_once(' ')?;
            matches!(tag, "S" | "s").then(|| path.to_string())
        })
        .collect();
    if hidden.is_empty() {
        return hidden;
    }
    let mut args = vec!["update-index", "--no-skip-worktree", "--"];
    args.extend(hidden.iter().map(String::as_str));
    if git(&args).is_none() {
        tracing::warn!(worktree = %worktree.display(), files = ?hidden, "Could not clear skip-worktree on agtx files");
        return Vec::new();
    }
    let mut args = vec!["checkout", "--"];
    args.extend(hidden.iter().map(String::as_str));
    let _ = git(&args);
    let _ = std::fs::remove_file(worktree.join(super::DEPLOY_MARKER));
    tracing::info!(worktree = %worktree.display(), files = ?hidden, "Restored hidden agtx files before merge");
    hidden
}

/// Marks agtx's block in `info/exclude` so it is written once and is obvious to
/// anyone who finds it.
pub(super) const AGTX_EXCLUDE_MARKER: &str = "# agtx: files agtx writes into worktrees";

/// Hide agtx's own bookkeeping from git, so it does not read as the agent's
/// uncommitted work.
///
/// Without this, `.agtx/` and the per-agent config agtx deploys show as
/// untracked in every worktree — and `has_changes`, which the Done guard reads
/// from `git status --porcelain`, counts untracked files. agtx's own writes
/// would trip agtx's own guard on a project's first task, before any
/// `.gitignore` exists, and a guard that cries wolf first and means it second
/// stops being believed.
///
/// **There is exactly one place this can go.** Measured against git 2.55.0: a
/// per-worktree `.git/worktrees/<name>/info/exclude` is *ignored*; only
/// `$GIT_COMMON_DIR/info/exclude` takes effect, and it applies to the main
/// checkout as well as every worktree.
///
/// Sharing it with the user's own checkout is safe because **exclude patterns
/// only affect untracked files** — also measured: a tracked `.mcp.json` still
/// reports its modification with `.mcp.json` excluded. So a
/// project that deliberately tracks any of these keeps tracking it, and nothing
/// a user committed can be hidden. What this changes is only whether files agtx
/// created show up as noise.
pub(super) fn exclude_agtx_files_from_git(worktree: &Path) {
    let Ok(out) = std::process::Command::new("git")
        .current_dir(worktree)
        .args(["rev-parse", "--git-common-dir"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if common.is_empty() {
        return;
    }
    // `--git-common-dir` answers relative to the worktree unless it is absolute.
    let common = {
        let p = Path::new(&common);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            worktree.join(p)
        }
    };

    let exclude = common.join("info").join("exclude");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.contains(AGTX_EXCLUDE_MARKER) {
        return;
    }

    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "\n{AGTX_EXCLUDE_MARKER}\n\
         # Only untracked files are affected; anything this project tracks is untouched.\n\
         # Delete this block to see them in `git status` again.\n"
    ));
    for pattern in AGTX_WRITTEN_PATHS {
        out.push_str(pattern);
        out.push('\n');
    }

    if let Some(dir) = exclude.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    if let Err(e) = std::fs::write(&exclude, out) {
        tracing::warn!(path = %exclude.display(), error = %e, "Failed to write git exclude");
    }
}

/// Terminate everything a task started, before its window and worktree go.
///
/// Two ways of finding them, because neither alone is enough:
///
/// - **By environment.** `create_window` sets `AGTX_TASK_ID` on the tmux window,
///   and a child inherits the environment at spawn and never loses it. This is
///   what catches a *daemonized* process: one reparented to init as soon as it
///   was backgrounded still carries the task id. Attribution is exact, and
///   enumerating costs ~0.1s.
/// - **By descent from the pane.** The backstop for anything that never received
///   the environment.
///
/// Walking the pane's descendants alone is not enough: a process reparented to
/// init *before* cleanup runs is no longer in the tree, so ordering the walk
/// ahead of `kill-window` — necessary, since the links vanish with the window —
/// still misses exactly the case that matters.
///
/// The alternatives were measured and rejected. A cwd scan
/// (`lsof -u <uid> -d cwd`) takes ~12s, and `lsof +D <worktree>` walks the tree
/// — 26s on a large checkout — while matching nothing once the directory is
/// gone. Session id is not readable per-process from `ps` on macOS.
///
/// Children are signalled before parents so a supervisor cannot restart one on
/// the way down. Best-effort by design: a process that has already exited is
/// skipped rather than treated as a failure. Cleanup runs on a background thread
/// after the task is already Done, and there is nothing useful to abort.
pub(super) fn reap_task_processes(task_id: &str, target: &str, tmux_ops: &dyn TmuxOperations) {
    let mut victims = processes_for_task(task_id);
    for pid in pane_descendants(target, tmux_ops) {
        if !victims.contains(&pid) {
            victims.push(pid);
        }
    }
    // Never signal agtx itself. It carries no `AGTX_TASK_ID` and is not
    // descended from the pane, so this cannot currently match — it is here
    // because the cost of being wrong is killing the board mid-cleanup.
    let me = std::process::id();
    victims.retain(|pid| *pid != me);

    if victims.is_empty() {
        return;
    }
    tracing::info!(
        task_id = %task_id,
        target = %target,
        count = victims.len(),
        "Terminating processes started by a task"
    );
    signal_all(&victims, "TERM");
    std::thread::sleep(std::time::Duration::from_millis(300));
    signal_all(&victims, "KILL");
}

/// Every process carrying this task's `AGTX_TASK_ID`, however it was reparented.
///
/// Reads `/proc/<pid>/environ` where it exists and falls back to `ps -Eww`,
/// which is what macOS offers. The two cannot share one command: Linux's `ps -E`
/// means something else entirely.
pub(super) fn processes_for_task(task_id: &str) -> Vec<u32> {
    let needle = format!("{}={}", hook_status::ENV_TASK_ID, task_id);

    if Path::new("/proc").is_dir() {
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                // NUL-separated; a lossy read is fine, the needle is ASCII.
                if let Ok(env) = std::fs::read(entry.path().join("environ")) {
                    if String::from_utf8_lossy(&env)
                        .split('\0')
                        .any(|v| v == needle)
                    {
                        found.push(pid);
                    }
                }
            }
        }
        return found;
    }

    // `-A` is load-bearing: without a process selector `ps` lists only the
    // processes attached to the caller's own terminal, so a daemonized orphan —
    // the entire reason this function exists — never appears. Verified against a
    // real survivor: no selector found nothing, `-A` found it.
    let Ok(out) = std::process::Command::new("ps")
        .args(["-AEww", "-o", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    pids_matching_env(&String::from_utf8_lossy(&out.stdout), &needle)
}

/// Pick the pids out of `ps -Eww -o pid=,command=` output whose line carries
/// `needle`.
///
/// Split out because the surrounding call cannot be tested reliably: whether
/// `ps` exposes another process's environment depends on the platform and on
/// how the caller itself was launched. The parsing is what can regress, and a
/// mis-parse here signals the wrong pids to kill.
pub(super) fn pids_matching_env(ps_output: &str, needle: &str) -> Vec<u32> {
    ps_output
        .lines()
        .filter(|line| line.contains(needle))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

/// Every process descended from a task pane, deepest first.
pub(super) fn pane_descendants(target: &str, tmux_ops: &dyn TmuxOperations) -> Vec<u32> {
    let Some(root) = tmux_ops.pane_pid(target) else {
        return Vec::new();
    };
    // pid 0 and pid 1 are the roots of the whole process tree — on macOS pid 0
    // is the ancestor of launchd, so `descendants_of(0)` returns *every process
    // on the machine*. A pane can never legitimately be either, so a value this
    // low means tmux answered with something that is not a pane pid, and the
    // only safe response is to reap nothing.
    if root <= 1 {
        tracing::warn!(target = %target, pane_pid = root, "Refusing to reap from a root pid");
        return Vec::new();
    }
    descendants_of(root)
}

/// Send one signal to every pid, children before parents.
///
/// Shelling out to `kill` rather than taking a `libc` dependency for two
/// signals: this file already reaches git and tmux the same way, and it keeps
/// the whole path free of `unsafe`.
pub(super) fn signal_all(pids: &[u32], signal: &str) {
    if pids.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("kill");
    cmd.arg(format!("-{signal}"));
    for pid in pids.iter().rev() {
        cmd.arg(pid.to_string());
    }
    // Non-zero here means "already gone", which is the desired end state.
    let _ = cmd.output();
}

/// Every descendant of `root`, parents before children.
///
/// Built from one `ps` snapshot rather than by walking `/proc`, which does not
/// exist on macOS. `root` itself is excluded — `kill-window` owns the pane.
pub(super) fn descendants_of(root: u32) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-Ao", "pid=,ppid="])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);

    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        if let (Some(Ok(pid)), Some(Ok(ppid))) = (
            it.next().map(str::parse::<u32>),
            it.next().map(str::parse::<u32>),
        ) {
            children.entry(ppid).or_default().push(pid);
        }
    }

    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        for &child in children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
            // A cycle is impossible in a real process tree, but the snapshot is
            // read from text and a malformed row must not spin forever.
            if child != root && !found.contains(&child) {
                found.push(child);
                queue.push_back(child);
            }
        }
    }
    found
}

/// Where a task's working directory comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WorktreeMode {
    /// A git worktree cut from `repo_root` — the normal case.
    Git,
    /// `repo_root` itself, no worktree (`skip_worktree`).
    InPlace,
    /// A plain directory under the workspace, for an epic that spans its
    /// repositories: `{board_root}/.agtx/epics/{slug}`, no git at all. What its
    /// codebase is comes from `SetupParams::epic_repos`.
    Scratch,
}

/// Cut a git worktree; on failure, fall back to the path it would have had so
/// the window still opens (and the agent reports the missing checkout).
fn git_worktree(
    git_ops: &dyn GitOperations,
    repo_root: &Path,
    slug: &str,
    base_branch: &str,
    worktree_dir: &str,
    branch_prefix: &str,
) -> String {
    match git_ops.create_worktree(repo_root, slug, base_branch, worktree_dir, branch_prefix) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("Failed to create worktree: {}", e);
            repo_root
                .join(worktree_dir)
                .join(slug)
                .to_string_lossy()
                .to_string()
        }
    }
}

/// `.agtx/repos.md` in a workspace epic's directory: what "the codebase" means
/// there. Written for a scratch epic and for a repo epic alike — a repo epic's
/// children may still land in the other repositories.
pub(super) fn repos_md(board_root: &Path, repos: &[crate::workspace::RepoEntry]) -> String {
    let mut out = format!(
        "# Workspace repositories\n\n\
         This epic belongs to the workspace at `{}`. Its codebase is these git \
         repositories (read them in place; do not modify them from here), and \
         each child task it is split into names one of them:\n\n",
        board_root.display()
    );
    for r in repos {
        out.push_str(&format!("- `{}` — {}\n", r.rel, r.root.display()));
    }
    out
}

/// Where a workspace epic with no repository does its research.
pub(super) fn scratch_epic_dir(board_root: &Path, slug: &str) -> PathBuf {
    board_root.join(".agtx").join("epics").join(slug)
}

/// Everything `setup_task_worktree` needs besides the task and the trait objects.
///
/// Owned, because every caller moves it into a setup thread. Two roots, because
/// in a workspace they differ: git and `copy_files` run against the task's
/// repository, while the MCP server, the tmux session and the epic archive
/// belong to the board.
#[derive(Debug, Clone)]
pub(super) struct SetupParams {
    /// The git repository the worktree is cut from; also the `copy_files` source.
    pub(super) repo_root: PathBuf,
    /// The board's own root: `mcp-serve` target, tmux session cwd, archive.
    pub(super) board_root: PathBuf,
    pub(super) tmux_project_name: String,
    /// Used only for agents without native skill invocation, or the argv launch.
    pub(super) prompt: String,
    pub(super) base_branch: String,
    pub(super) worktree_dir: String,
    pub(super) branch_prefix: String,
    pub(super) copy_files: Option<String>,
    pub(super) init_script: Option<String>,
    pub(super) skip_init_scripts: bool,
    pub(super) mode: WorktreeMode,
    /// The workspace's repositories, for an epic on a workspace board (written to
    /// `.agtx/repos.md`); empty for every other task.
    pub(super) epic_repos: Vec<crate::workspace::RepoEntry>,
    /// The board is a workspace: a git worktree must come from a repository
    /// beneath it, never from the board root itself.
    pub(super) workspace: bool,
    pub(super) agent_hooks: bool,
    pub(super) plugin: Option<WorkflowPlugin>,
    pub(super) agent: String,
    pub(super) all_phase_agents: Vec<String>,
    pub(super) referenced_tasks: Vec<ReferencedTaskInfo>,
    /// The launch-lane skill command; `None` keeps the send-after-ready path.
    pub(super) skill_cmd: Option<String>,
    /// The agent profile the task resolves to (its own, else the board's), and
    /// the window environment it selects. Resolved by the caller: setup runs on
    /// a thread with no config.
    pub(super) profile: Option<String>,
    pub(super) profile_env: Vec<(String, String)>,
    /// A restart of a session in a worktree that was already set up (research
    /// restarted with `R`): the project's `copy_files`/`copy_dirs`/`init_script`
    /// and the plugin's `init_script` are not run again — they already ran, and
    /// rerunning them could clobber the agent's work. Skills, hooks, MCP configs
    /// and references are still redeployed.
    pub(super) restart: bool,
}

/// Set up a worktree and tmux window for a task.
/// Creates worktree, initializes it (copy files + init script), creates tmux window with agent.
/// Updates task fields (session_name, worktree_path, branch_name) in place.
/// Returns the tmux target string on success.
///
/// `prompt` is used only for agents without native skill invocation (fallback).
/// For agents with skill support, the agent starts with no prompt and the skill command
/// is sent later via send_keys (see the acceptance thread in move_task_right).
pub(super) fn setup_task_worktree(
    task: &mut Task,
    params: &SetupParams,
    tmux_ops: &dyn TmuxOperations,
    git_ops: &dyn GitOperations,
    agent_ops: &dyn AgentOperations,
) -> Result<WorktreeSetup> {
    let SetupParams {
        repo_root,
        board_root,
        tmux_project_name,
        prompt,
        base_branch,
        worktree_dir,
        branch_prefix,
        copy_files,
        init_script,
        skip_init_scripts,
        mode,
        epic_repos,
        workspace,
        agent_hooks,
        plugin,
        agent: agent_name,
        all_phase_agents,
        referenced_tasks,
        skill_cmd,
        profile,
        profile_env,
        restart,
    } = params;
    let (repo_root, board_root) = (repo_root.as_path(), board_root.as_path());
    let (skip_init_scripts, agent_hooks) = (*skip_init_scripts, *agent_hooks);
    let (copy_files, init_script) = (copy_files.clone(), init_script.clone());
    let skill_cmd = skill_cmd.as_deref();
    let unique_slug = generate_task_slug(&task.id, &task.title);
    let window_name = format!("task-{}", unique_slug);
    let target = format!("{}:{}", tmux_project_name, window_name);

    let worktree_path_str = match mode {
        // `skip_worktree`: use the repository directly. Useful for isolated
        // environments (e.g. Docker) where the repo is already the working copy.
        WorktreeMode::InPlace => repo_root.to_string_lossy().to_string(),
        WorktreeMode::Scratch => {
            let dir = scratch_epic_dir(board_root, &unique_slug);
            std::fs::create_dir_all(dir.join(".agtx"))?;
            dir.to_string_lossy().to_string()
        }
        WorktreeMode::Git => {
            // In a workspace the repository must be one beneath it. Anything else
            // would run git in the workspace directory — or, if the workspace
            // sits inside a repository, cut a worktree from *that* one, and
            // `has_no_commits` → `create_initial_commit` would commit to it.
            if *workspace && (repo_root == board_root || !git::is_git_toplevel(repo_root)) {
                anyhow::bail!(
                    "{} is not a repository of this workspace — set the task's repo",
                    repo_root.display()
                );
            }
            git_worktree(git_ops, repo_root, &unique_slug, base_branch, worktree_dir, branch_prefix)
        }
    };

    // Initialize worktree: copy files and run init script
    // Merge plugin-level copy_files with project-level copy_files
    let worktree_path = Path::new(&worktree_path_str);
    let scratch = matches!(mode, WorktreeMode::Scratch);
    if !epic_repos.is_empty() {
        let agtx_dir = worktree_path.join(".agtx");
        std::fs::create_dir_all(&agtx_dir)?;
        std::fs::write(agtx_dir.join("repos.md"), repos_md(board_root, epic_repos))?;
    }
    let copy_dirs = plugin
        .as_ref()
        .map_or_else(Vec::new, |p| p.copy_dirs.clone());
    let merged_copy_files = {
        let mut parts: Vec<String> = Vec::new();
        if let Some(ref cf) = copy_files {
            if !cf.trim().is_empty() {
                parts.push(cf.clone());
            }
        }
        if let Some(ref p) = plugin {
            if !p.copy_files.is_empty() {
                parts.push(p.copy_files.join(","));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(","))
        }
    };
    // A scratch directory has no repository to copy from or initialise; a
    // restart reuses a worktree that was initialised when it was first set up.
    let init_warnings = if scratch || *restart {
        Vec::new()
    } else {
        git_ops.initialize_worktree(
            repo_root,
            worktree_path,
            merged_copy_files,
            init_script,
            copy_dirs,
        )
    };
    let warning = init_warnings.first().map(|first| {
        let detail: String = first
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        match init_warnings.len() {
            1 => format!("Worktree setup: {detail}"),
            count => format!("Worktree setup: {detail} (+{} more)", count - 1),
        }
    });

    // Write skills to worktree .agtx/skills/ and agent-native discovery paths
    // Deploy for all unique agents configured across phases
    let agent_refs: Vec<&str> = all_phase_agents.iter().map(|s| s.as_str()).collect();
    write_skills_to_worktree(
        &worktree_path_str,
        board_root,
        plugin,
        &agent_refs,
        agent_hooks,
    );

    // Copy referenced task artifacts into .agtx/references/
    if !referenced_tasks.is_empty() {
        let refs_dir = worktree_path.join(".agtx").join("references");
        for ref_info in referenced_tasks {
            if ref_info.parent_epic {
                copy_epic_research(ref_info, board_root, &refs_dir);
                continue;
            }
            // 1. Git diff of referenced task's branch
            if let Some(ref branch) = ref_info.branch_name {
                if let Ok(output) = std::process::Command::new("git")
                    .args(["diff", &format!("main..{}", branch)])
                    .current_dir(ref_info.repo_root.as_deref().unwrap_or(repo_root))
                    .output()
                {
                    if output.status.success() && !output.stdout.is_empty() {
                        let _ = std::fs::create_dir_all(&refs_dir);
                        let diff_path = refs_dir.join(format!("{}.diff", ref_info.slug));
                        let _ = std::fs::write(&diff_path, &output.stdout);
                    }
                }
            }
            // 2. Copy artifact files from referenced task's worktree (if it still exists)
            if let Some(ref wt) = ref_info.worktree_path {
                let wt_path = Path::new(wt);
                if wt_path.exists() {
                    let dest = refs_dir.join(&ref_info.slug);
                    let _ = std::fs::create_dir_all(&dest);
                    // Copy common artifact locations
                    for pattern in &[".agtx/skills", ".planning"] {
                        let src = wt_path.join(pattern);
                        if src.exists() {
                            let target_dir = dest.join(pattern);
                            let _ = crate::git::copy_dir_recursive(&src, &target_dir);
                        }
                    }
                }
            }
        }
    }

    // Run plugin init_script (in addition to project init_script)
    // Supports {agent} placeholder for agent-specific initialization
    if !skip_init_scripts && !*restart {
        if let Some(ref p) = plugin {
            if let Some(ref script) = p.init_script {
                let script = script.replace("{agent}", agent_name);
                tracing::info!(
                    script = %script,
                    agent = agent_name,
                    worktree = %worktree_path_str,
                    "Executing plugin init_script"
                );
                let output = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(&script)
                    .current_dir(&worktree_path_str)
                    .output();
                match output {
                    Ok(o) if !o.status.success() => {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        anyhow::bail!(
                            "Plugin init_script failed (exit {}): {}\n{}",
                            o.status.code().unwrap_or(-1),
                            script,
                            stderr.trim()
                        );
                    }
                    Err(e) => {
                        anyhow::bail!("Plugin init_script failed to run: {}\n{}", script, e);
                    }
                    _ => {}
                }
            }
        }
    }

    // Hand the opening message to the agent process when it can take one. That
    // removes the send-after-ready race entirely for the first message: there is
    // no window in which a keystroke can be dropped, and nothing to poll for.
    // Agents without a verified launch form — or a task too large for argv —
    // fall back to the historical path (launch bare, wait for readiness, type).
    let launch_text = compose_launch_text(skill_cmd, prompt);
    let launched_with_prompt =
        agent::spec::can_launch_with_prompt(agent_ops.prompt_injection(), &launch_text);
    let agent_cmd = if launched_with_prompt {
        agent_ops.build_interactive_command(&launch_text)
    } else {
        let has_skill_support = resolve_skill_command(
            plugin, "planning", agent_name, "", task.cycle, &task.id, true,
        )
        .is_some();
        if has_skill_support {
            agent_ops.build_interactive_command("")
        } else {
            agent_ops.build_interactive_command(prompt)
        }
    };

    // Ensure project tmux session exists
    ensure_project_tmux_session(tmux_project_name, board_root, tmux_ops);

    tracing::info!(
        task_id = %task.id,
        agent = agent_name,
        worktree = %worktree_path_str,
        "Agent session spawned"
    );

    tmux_ops.create_window(
        tmux_project_name,
        &window_name,
        &worktree_path_str,
        Some(agent_cmd),
        true,
        &agtx_task_env(&task.id, &worktree_path_str, profile_env),
    )?;
    task.profile = profile.clone();

    task.session_name = Some(target.clone());
    task.worktree_path = Some(worktree_path_str);
    task.branch_name = Some(format!("{}/{}", branch_prefix, unique_slug));

    Ok(WorktreeSetup {
        target,
        launched_with_prompt,
        warning,
    })
}

/// Delete task resources: kill tmux window, run cleanup script, remove worktree, delete branch.
/// `project_path` is the board root, `repo_root` the task's repository.
pub(super) fn delete_task_resources(
    task: &Task,
    cleanup_script: Option<&str>,
    project_path: &Path,
    repo_root: &Path,
    tmux_ops: &dyn TmuxOperations,
    git_ops: &dyn GitOperations,
) {
    // Same prune as the Done path: a deleted task's worktree is just as gone.
    if let (Some(worktree), Some(home)) = (&task.worktree_path, agent_trust_home()) {
        let _ = agent::trust::forget(&task.agent, Path::new(worktree), &home);
    }

    // Kill tmux window if exists
    if let Some(ref session_name) = task.session_name {
        let _ = tmux_ops.kill_window(session_name);
    }

    // Removing the worktree does not depend on there being a branch. Nesting the
    // two leaked the checkout for every task that had a worktree and no branch —
    // a setup that failed after `create_worktree`, or a worktree created for a
    // research session that never reached Planning.
    if let Some(ref worktree) = task.worktree_path {
        run_cleanup_script_for_worktree(cleanup_script, Path::new(worktree));
        let scratch = is_scratch_dir(project_path, worktree);
        remove_task_dir(project_path, repo_root, worktree, git_ops);

        // Deleting the branch stays paired with having had a worktree, and is not
        // hoisted out with the removal above. A task with a branch but no worktree
        // is one that reached Done, where the workflow keeps the branch on
        // purpose — and `delete_branch` is `git branch -D`, so hoisting it would
        // silently force-delete work the user was told was preserved.
        //
        // A scratch directory never had a branch, whatever `branch_name` says.
        if let (Some(branch_name), false) = (&task.branch_name, scratch) {
            let _ = git_ops.delete_branch(repo_root, branch_name);
        }
    }
}

/// Collect git diff content from a worktree
/// Returns formatted diff sections (unstaged, staged, untracked)
pub(super) fn collect_task_diff(
    worktree_path: &str,
    git_ops: &dyn GitOperations,
    exclude_prefixes: &[&str],
) -> String {
    let worktree = Path::new(worktree_path);
    let mut sections = Vec::new();

    // Unstaged changes (modified tracked files)
    let unstaged = git_ops.diff(worktree);
    if !unstaged.trim().is_empty() {
        sections.push(format!("=== Unstaged Changes ===\n\n{}", unstaged));
    }

    // Staged changes
    let staged = git_ops.diff_cached(worktree);
    if !staged.trim().is_empty() {
        sections.push(format!("=== Staged Changes ===\n\n{}", staged));
    }

    // Untracked files - show as diff (new file content)
    let untracked = git_ops.list_untracked_files(worktree);
    if !untracked.trim().is_empty() {
        let mut untracked_section = String::from("=== Untracked Files ===\n");
        for file in untracked.lines() {
            let file = file.trim();
            if file.is_empty() {
                continue;
            }
            // Skip files in copied directories (agent configs, plugin dirs)
            if exclude_prefixes
                .iter()
                .any(|prefix| file.starts_with(&format!("{}/", prefix.trim_end_matches('/'))))
            {
                continue;
            }
            // Show diff for untracked file (as if adding new file)
            let file_diff = git_ops.diff_untracked_file(worktree, file);
            if !file_diff.trim().is_empty() {
                untracked_section.push_str(&format!("\n{}", file_diff));
            } else {
                // Fallback: just show file name
                untracked_section.push_str(&format!("\n+++ new file: {}\n", file));
            }
        }
        sections.push(untracked_section);
    }

    if sections.is_empty() {
        format!("(no changes)\n\nWorktree: {}", worktree_path)
    } else {
        sections.join("\n\n")
    }
}

/// The revision a PR's commits are counted against: the configured base as
/// stored (a revision such as `origin/main`), else `origin/HEAD`, the remote
/// default branch `gh pr create` targets when no `--base` is given.
pub(super) fn pr_count_base(base: Option<&str>) -> String {
    base.map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("origin/HEAD")
        .to_string()
}

/// `Some(count_base)` when the worktree holds nothing a PR could carry: no
/// uncommitted changes and no commits ahead of the base. `None` when there is
/// something to carry, or when the count fails (`gh` then decides).
pub(super) fn nothing_to_pr(
    git_ops: &dyn GitOperations,
    worktree_path: &Path,
    base: Option<&str>,
) -> Option<String> {
    if git_ops.has_changes(worktree_path) {
        return None;
    }
    let count_base = pr_count_base(base);
    match git_ops.commits_ahead(worktree_path, &count_base) {
        Ok(0) => Some(count_base),
        _ => None,
    }
}

/// Create a PR with provided title and body, return (pr_number, pr_url)
///
/// `base` is the branch the PR targets as the task or its repository records
/// it — possibly a revision like `origin/main`, which is turned into the branch
/// name GitHub expects. `None` (or blank) passes no `--base`, so `gh` uses the
/// repository's default branch.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_pr_with_content(
    task: &Task,
    project_path: &Path,
    base: Option<&str>,
    pr_title: &str,
    pr_body: &str,
    git_ops: &dyn GitOperations,
    git_provider_ops: &dyn GitProviderOperations,
    agent_ops: &dyn AgentOperations,
) -> Result<(i32, String)> {
    let worktree = task.worktree_path.as_deref().unwrap_or(".");
    let worktree_path = Path::new(worktree);

    // Stage all changes
    git_ops.add_all(worktree_path)?;

    // Check if there are changes to commit
    let has_changes = git_ops.has_changes(worktree_path);

    // Commit if there are staged changes
    if has_changes {
        let commit_msg = format!(
            "{}\n\nCo-Authored-By: {}",
            pr_title,
            agent_ops.co_author_string()
        );
        git_ops.commit(worktree_path, &commit_msg)?;
    }

    // Refuse a branch with nothing to carry before pushing it: GitHub rejects
    // the PR anyway, and the push would leave an empty branch on the remote.
    // A failed count is not a refusal: `gh` decides, as it would without this.
    if let Some(branch) = &task.branch_name {
        let count_base = pr_count_base(base);
        if let Ok(0) = git_ops.commits_ahead(worktree_path, &count_base) {
            anyhow::bail!(
                "{branch} has no commits that {count_base} lacks, so there is nothing \
                 to open a pull request for.\n\nMove the task to Review without a PR \
                 ([n] when asked), or to Done."
            );
        }
    }

    // Push the branch
    if let Some(branch) = &task.branch_name {
        git_ops.push(worktree_path, branch, true)?;
    }

    // Create PR (the base may be a stacked task's branch)
    let base = base
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| crate::git::base_branch_name(project_path, b));
    git_provider_ops.create_pr(
        project_path,
        pr_title,
        pr_body,
        task.branch_name.as_deref().unwrap_or(""),
        base,
    )
}

/// Push changes to an existing PR (commit and push only, no PR creation)
pub(super) fn push_changes_to_existing_pr(
    task: &Task,
    git_ops: &dyn GitOperations,
    agent_ops: &dyn AgentOperations,
) -> Result<String> {
    let worktree = task.worktree_path.as_deref().unwrap_or(".");
    let worktree_path = Path::new(worktree);

    // Stage all changes
    git_ops.add_all(worktree_path)?;

    // Check if there are changes to commit
    let has_changes = git_ops.has_changes(worktree_path);

    // Commit if there are staged changes
    if has_changes {
        let commit_msg = format!(
            "Address review comments\n\nCo-Authored-By: {}",
            agent_ops.co_author_string()
        );
        git_ops.commit(worktree_path, &commit_msg)?;
    }

    // Push the branch
    if let Some(branch) = &task.branch_name {
        git_ops.push(worktree_path, branch, false)?;
    }

    // Return the existing PR URL
    Ok(task
        .pr_url
        .clone()
        .unwrap_or_else(|| "Changes pushed to existing PR".to_string()))
}
