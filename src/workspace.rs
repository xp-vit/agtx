//! Workspaces: one board over a folder of git repositories.
//!
//! A directory whose `.agtx/config.toml` says `workspace = true` is a board
//! root without being a repository. Its tasks each name a repository beneath it
//! (`Task::repo_path`, relative to the workspace), and every git operation for a
//! task runs in that repository. Everything that belongs to the board — the
//! database, the tmux session, the plugin, the MCP server every worktree talks
//! to, the epic archive — stays at the workspace root.
//!
//! Two roots, then, and the whole design is keeping them apart:
//!
//! - **repo root** (`task_repo_root`): `create_worktree`, `remove_worktree`,
//!   `delete_branch`, `copy_files`, merging, PRs, conflict checks.
//! - **board root**: everything else.
//!
//! In a single-repo project the two are the same directory and a task's
//! `repo_path` is `None`, so nothing here changes how such a project behaves.

use std::path::{Path, PathBuf};

use crate::config::{MergedConfig, ProjectConfig, TrustStore};

/// Whether `path` is declared a workspace in its own `.agtx/config.toml`.
///
/// Read from the file rather than inferred from the directory's contents: a
/// folder that happens to hold several repositories is not a workspace until
/// someone says so, and a workspace stays one while it holds none.
pub fn is_workspace(path: &Path) -> bool {
    ProjectConfig::load(path)
        .ok()
        .and_then(|c| c.workspace)
        .unwrap_or(false)
}

/// Whether `path` can be opened as a board: a workspace, or a git repository.
///
/// The workspace check comes first because a workspace may itself sit inside a
/// repository, where `is_git_repo` would also answer true.
pub fn is_board_root(path: &Path) -> bool {
    is_workspace(path) || crate::git::is_git_repo(path)
}

/// One repository of a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    /// Path relative to the workspace, with `/` separators — what a task stores.
    pub rel: String,
    /// Display name: the last component of `rel`.
    pub name: String,
    /// Absolute path.
    pub root: PathBuf,
}

/// A workspace and the repositories found in it.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub repos: Vec<RepoEntry>,
    /// Why a declared repository was skipped — shown once, not fatal.
    pub warnings: Vec<String>,
}

impl Workspace {
    /// Load the workspace at `root`, or `None` when `root` is not one.
    pub fn load(root: &Path) -> Option<Self> {
        let config = ProjectConfig::load(root).ok()?;
        if !config.workspace.unwrap_or(false) {
            return None;
        }
        let (repos, warnings) = discover_repos(root, &config);
        Some(Self {
            root: root.to_path_buf(),
            repos,
            warnings,
        })
    }

    /// The repository stored as `rel`, if the workspace still has it.
    pub fn repo(&self, rel: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| r.rel == rel)
    }

    /// Resolve what a caller named — a relative path or a display name — to a
    /// repository. A relative path wins over a name, since two nested repos
    /// can share a last component.
    pub fn find(&self, rel_or_name: &str) -> Option<&RepoEntry> {
        let wanted = rel_or_name.trim().trim_end_matches('/');
        self.repo(wanted)
            .or_else(|| self.repos.iter().find(|r| r.name == wanted))
    }
}

/// The repositories of the workspace at `root`.
///
/// With `repos` set, exactly those, in the order listed. Each must resolve
/// inside the workspace and be the top of a git working tree; anything else is
/// skipped with a warning rather than failing the board. Without it, every
/// direct child directory with a `.git` (directory, or the file a linked
/// worktree or submodule has), sorted by name, hidden directories excluded.
pub fn discover_repos(root: &Path, config: &ProjectConfig) -> (Vec<RepoEntry>, Vec<String>) {
    let mut repos = Vec::new();
    let mut warnings = Vec::new();
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    match &config.repos {
        Some(list) => {
            for raw in list {
                let rel = normalize_rel(raw);
                if rel.is_empty() {
                    warnings.push(format!("repos: \"{raw}\" names the workspace itself"));
                    continue;
                }
                let path = root.join(&rel);
                let inside = path
                    .canonicalize()
                    .map(|p| p.starts_with(&canonical_root) && p != canonical_root)
                    .unwrap_or(false);
                if !inside {
                    warnings.push(format!(
                        "repos: \"{raw}\" is not a directory inside the workspace"
                    ));
                    continue;
                }
                if !crate::git::is_git_toplevel(&path) {
                    warnings.push(format!("repos: \"{raw}\" is not a git repository"));
                    continue;
                }
                if repos.iter().any(|r: &RepoEntry| r.rel == rel) {
                    continue;
                }
                repos.push(entry(root, rel));
            }
        }
        None => {
            let mut names: Vec<String> = std::fs::read_dir(root)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| !n.starts_with('.'))
                .filter(|n| root.join(n).join(".git").exists())
                .collect();
            names.sort();
            repos.extend(names.into_iter().map(|n| entry(root, n)));
        }
    }
    (repos, warnings)
}

fn entry(root: &Path, rel: String) -> RepoEntry {
    let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
    RepoEntry {
        root: root.join(&rel),
        name,
        rel,
    }
}

/// `./svc-a/` → `svc-a`, `a\b` → `a/b`. Leaves `..` in place, so the
/// inside-the-workspace check sees it.
fn normalize_rel(raw: &str) -> String {
    raw.replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// The `repos` list to write once `rel` is taken off the board, or `None` when
/// the workspace does not have `rel`.
///
/// With `repos` set, every other raw entry is kept verbatim — including one
/// currently skipped with a warning, which a removal must not silently clean
/// up — and an entry is matched by its normalised form (`./svc-a/` is
/// `svc-a`). Without it, the discovered list is materialised minus `rel`:
/// discovery stops there, which is what lets a removed child stay removed.
/// The result may be empty — `repos = []` means "none", not "discover".
pub fn repos_after_removal(root: &Path, config: &ProjectConfig, rel: &str) -> Option<Vec<String>> {
    match &config.repos {
        Some(list) => {
            let kept: Vec<String> = list
                .iter()
                .filter(|raw| normalize_rel(raw) != rel)
                .cloned()
                .collect();
            (kept.len() != list.len()).then_some(kept)
        }
        None => {
            let rels: Vec<String> = discover_repos(root, config)
                .0
                .into_iter()
                .map(|r| r.rel)
                .collect();
            rels.iter()
                .any(|r| r == rel)
                .then(|| rels.into_iter().filter(|r| r != rel).collect())
        }
    }
}

/// A direct child directory of a workspace that is not on its board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildDir {
    pub rel: String,
    /// At the top of a git working tree — only these can be added.
    pub is_repo: bool,
}

/// Direct child directories of the workspace that are not on its board,
/// sorted by name; hidden ones are skipped. With `repos` set, "on the board"
/// means listed there; with it unset, discovery lists every child repository,
/// so only the non-repository directories remain.
pub fn unlisted_children(root: &Path, config: &ProjectConfig) -> Vec<ChildDir> {
    let listed: Option<Vec<String>> = config
        .repos
        .as_ref()
        .map(|list| list.iter().map(|r| normalize_rel(r)).collect());
    let mut children: Vec<ChildDir> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| !n.starts_with('.'))
        .filter(|n| listed.as_ref().is_none_or(|l| !l.contains(n)))
        .map(|rel| ChildDir {
            is_repo: crate::git::is_git_toplevel(&root.join(&rel)),
            rel,
        })
        .filter(|c| listed.is_some() || !c.is_repo)
        .collect();
    children.sort_by(|a, b| a.rel.cmp(&b.rel));
    children
}

/// Direct child repositories of the workspace that its `repos` list leaves
/// out — what can be added. Empty when `repos` is unset: discovery already
/// lists every child.
pub fn undeclared_repos(root: &Path, config: &ProjectConfig) -> Vec<String> {
    unlisted_children(root, config)
        .into_iter()
        .filter(|c| c.is_repo)
        .map(|c| c.rel)
        .collect()
}

/// The `repos` list with `rel` appended, unless an entry already names it.
pub fn repos_after_addition(config: &ProjectConfig, rel: &str) -> Vec<String> {
    let mut list = config.repos.clone().unwrap_or_default();
    if !list.iter().any(|r| normalize_rel(r) == rel) {
        list.push(rel.to_string());
    }
    list
}

/// The repository a task's git work runs in: the board root itself for a
/// single-repo project (`repo_path` unset), else the named repository beneath
/// it. Pure — it neither checks the directory exists nor that it is a repo.
pub fn task_repo_root(board_root: &Path, repo_path: Option<&str>) -> PathBuf {
    match repo_path.map(str::trim).filter(|r| !r.is_empty()) {
        Some(rel) => board_root.join(rel),
        None => board_root.to_path_buf(),
    }
}

/// The settings that belong to a task's repository rather than to the board.
///
/// For a single-repo task these are exactly the board's own values; in a
/// workspace a repository's `.agtx/config.toml` overrides them field by field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSettings {
    pub root: PathBuf,
    pub base_branch: String,
    pub worktree_dir: String,
    pub branch_prefix: String,
    pub copy_files: Option<String>,
    pub init_script: Option<String>,
    pub cleanup_script: Option<String>,
    pub github_url: Option<String>,
    pub skip_worktree: bool,
    /// The agent profile this repository's tasks launch under unless a task
    /// names its own: the repository's `default_profile`, else the board's.
    /// Only a name (profiles are defined in the global config), so it needs no
    /// trust. An empty value in the repository's config means "no profile",
    /// overriding the board's.
    pub default_profile: Option<String>,
    /// Whether this repository's own config is trusted. Always true when it
    /// has none, or for a single-repo task (whose trust the board already
    /// applied to `merged`).
    pub trusted: bool,
}

impl RepoSettings {
    /// Combine the board's merged config with a repository's own.
    ///
    /// `repo_cfg` is `None` for a single-repo task. An untrusted repository
    /// keeps its harmless overrides but loses the three dangerous fields —
    /// falling back to nothing, not to the workspace's values, since its own
    /// config is what said otherwise. `no_init_scripts` strips both scripts,
    /// whoever set them.
    pub fn resolve(
        root: PathBuf,
        merged: &MergedConfig,
        repo_cfg: Option<&ProjectConfig>,
        trusted: bool,
        no_init_scripts: bool,
    ) -> Self {
        let mut s = Self {
            root,
            base_branch: merged.base_branch.clone(),
            worktree_dir: merged.worktree_dir.clone(),
            branch_prefix: merged.branch_prefix.clone(),
            copy_files: merged.copy_files.clone(),
            init_script: merged.init_script.clone(),
            cleanup_script: merged.cleanup_script.clone(),
            github_url: merged.github_url.clone(),
            skip_worktree: merged.skip_worktree,
            default_profile: merged.default_profile.clone(),
            trusted: true,
        };
        if let Some(cfg) = repo_cfg {
            if let Some(v) = &cfg.base_branch {
                s.base_branch = v.clone();
            }
            if let Some(v) = &cfg.worktree_dir {
                s.worktree_dir = v.clone();
            }
            if let Some(v) = &cfg.branch_prefix {
                s.branch_prefix = v.clone();
            }
            if let Some(v) = &cfg.github_url {
                s.github_url = Some(v.clone());
            }
            if let Some(v) = cfg.skip_worktree {
                s.skip_worktree = v;
            }
            if let Some(v) = &cfg.default_profile {
                s.default_profile = Some(v.trim().to_string()).filter(|n| !n.is_empty());
            }
            s.trusted = trusted;
            if trusted {
                if cfg.copy_files.is_some() {
                    s.copy_files = cfg.copy_files.clone();
                }
                if cfg.init_script.is_some() {
                    s.init_script = cfg.init_script.clone();
                }
                if cfg.cleanup_script.is_some() {
                    s.cleanup_script = cfg.cleanup_script.clone();
                }
            } else {
                s.copy_files = None;
                s.init_script = None;
                s.cleanup_script = None;
            }
        }
        if no_init_scripts {
            s.init_script = None;
            s.cleanup_script = None;
        }
        s
    }

    /// The profile a task in this repository launches under: its own, else
    /// [`default_profile`](Self::default_profile). An empty string counts as
    /// unset.
    pub fn effective_profile(&self, task_profile: Option<&str>) -> Option<String> {
        task_profile
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_profile.clone())
    }

    /// Load the settings for the repository a task names.
    ///
    /// `repo_path = None` is a single-repo task: the board's own values, with
    /// no second config read. Otherwise the repository's `.agtx/config.toml`
    /// (if any) and its trust are read from disk.
    pub fn load(
        board_root: &Path,
        repo_path: Option<&str>,
        merged: &MergedConfig,
        no_init_scripts: bool,
    ) -> Self {
        let root = task_repo_root(board_root, repo_path);
        if root == board_root {
            return Self::resolve(root, merged, None, true, no_init_scripts);
        }
        let repo_cfg = ProjectConfig::load(&root).unwrap_or_default();
        let trusted = TrustStore::load()
            .map(|t| t.is_trusted(&root))
            .unwrap_or(false);
        Self::resolve(root, merged, Some(&repo_cfg), trusted, no_init_scripts)
    }
}

/// The tasks a board narrowed to one repository shows: that repository's
/// tasks, and every epic that is in it or has a child in it — the epic heads
/// the child's lane, so dropping it would orphan the lane.
pub fn filter_tasks_by_repo(tasks: Vec<crate::db::Task>, rel: &str) -> Vec<crate::db::Task> {
    let in_repo = |t: &crate::db::Task| t.repo_path.as_deref() == Some(rel);
    let epics_with_child: std::collections::HashSet<String> = tasks
        .iter()
        .filter(|t| in_repo(t))
        .filter_map(|t| t.parent_id.clone())
        .collect();
    tasks
        .into_iter()
        .filter(|t| in_repo(t) || (t.is_epic() && epics_with_child.contains(&t.id)))
        .collect()
}

/// Resolve the `repo` a caller gave for a task (MCP, phone) to what is stored.
///
/// - Not a workspace: `repo` must be absent — there is nothing to pick from.
/// - A workspace: a named repository must exist (matched by relative path or
///   name); a plain task must name one, an epic may not.
pub fn resolve_task_repo(
    workspace: Option<&Workspace>,
    repo: Option<&str>,
    is_epic: bool,
) -> Result<Option<String>, String> {
    let repo = repo.map(str::trim).filter(|r| !r.is_empty());
    let Some(ws) = workspace else {
        return match repo {
            Some(_) => Err("Error: repo is only valid on a workspace board".to_string()),
            None => Ok(None),
        };
    };
    match repo {
        Some(r) => ws.find(r).map(|e| Some(e.rel.clone())).ok_or_else(|| {
            let known: Vec<&str> = ws.repos.iter().map(|e| e.rel.as_str()).collect();
            format!(
                "Error: unknown repo {:?}; this workspace has: {}",
                r,
                if known.is_empty() {
                    "(none)".to_string()
                } else {
                    known.join(", ")
                }
            )
        }),
        None if is_epic => Ok(None),
        None => Err(
            "Error: on a workspace board every task needs a repo — call list_repos and pass repo"
                .to_string(),
        ),
    }
}
