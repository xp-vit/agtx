//! Traits for git operations to enable testing with mocks.

use anyhow::{Context, Result};
use std::path::Path;

#[cfg(feature = "test-mocks")]
use mockall::automock;

/// Operations for git worktree management
#[cfg_attr(feature = "test-mocks", automock)]
pub trait GitOperations: Send + Sync {
    /// Create a worktree for a task
    fn create_worktree(
        &self,
        project_path: &Path,
        task_slug: &str,
        base_branch: &str,
        worktree_dir: &str,
        branch_prefix: &str,
    ) -> Result<String>;

    /// Remove a worktree
    fn remove_worktree(&self, project_path: &Path, worktree_path: &str) -> Result<()>;

    /// Check if worktree exists
    fn worktree_exists(&self, project_path: &Path, task_slug: &str, worktree_dir: &str) -> bool;

    /// Delete a branch
    fn delete_branch(&self, project_path: &Path, branch_name: &str) -> Result<()>;

    /// Get unstaged diff
    fn diff(&self, worktree_path: &Path) -> String;

    /// Get staged diff
    fn diff_cached(&self, worktree_path: &Path) -> String;

    /// List untracked files
    fn list_untracked_files(&self, worktree_path: &Path) -> String;

    /// Get diff for untracked file (comparing to /dev/null)
    fn diff_untracked_file(&self, worktree_path: &Path, file: &str) -> String;

    /// `git diff --stat` of the working tree against the merge-base of `base`
    /// and HEAD: what a PR cut from this worktree would contain, uncommitted
    /// tracked changes included, without the base's own later commits. Falls
    /// back to the tip of `base` when no merge-base is found. Empty on failure.
    fn diff_stat_from_base(&self, worktree_path: &Path, base: &str) -> String;

    /// The same range as [`Self::diff_stat_from_base`], as a full uncoloured
    /// patch. Unbounded: the caller truncates it.
    fn diff_from_base(&self, worktree_path: &Path, base: &str) -> String;

    /// Subject and body of every commit on `base..HEAD`, one `- subject`
    /// entry each. Empty on failure.
    fn log_from_base(&self, worktree_path: &Path, base: &str) -> String;

    /// The latest `limit` commits on the current branch, one per line with
    /// ref names. When git refuses (an unborn branch, not a repository) the
    /// text says why, so a reader is never shown an empty list unexplained.
    fn log(&self, repo_path: &Path, limit: usize) -> String;

    /// Stage all changes
    fn add_all(&self, worktree_path: &Path) -> Result<()>;

    /// Check if there are uncommitted changes (returns true if there are changes)
    fn has_changes(&self, worktree_path: &Path) -> bool;

    /// Commit with message
    fn commit(&self, worktree_path: &Path, message: &str) -> Result<()>;

    /// Push branch to origin
    fn push(&self, worktree_path: &Path, branch: &str, set_upstream: bool) -> Result<()>;

    /// Commits on HEAD that `base` lacks (`git rev-list --count base..HEAD`).
    /// Err when `base` cannot be resolved or is not a safe revision.
    fn commits_ahead(&self, worktree_path: &Path, base: &str) -> Result<usize>;

    /// Fetch from origin and check if the feature branch has merge conflicts with the default branch.
    /// Uses `git merge-tree --write-tree` (Git 2.38+) which does NOT modify the working tree.
    /// Returns Ok(true) if conflicts exist, Ok(false) if clean merge.
    fn fetch_and_check_conflicts(&self, worktree_path: &Path) -> Result<bool>;

    /// List all files (tracked + untracked, respects .gitignore)
    fn list_files(&self, project_path: &Path) -> Vec<String>;

    /// Initialize a worktree by copying files and running init script
    /// Returns a list of warning messages for any issues encountered
    fn initialize_worktree(
        &self,
        project_path: &Path,
        worktree_path: &Path,
        copy_files: Option<String>,
        init_script: Option<String>,
        copy_dirs: Vec<String>,
    ) -> Vec<String>;
}

/// Real implementation using actual git commands
pub struct RealGitOps;

/// Stdout of a git command run in `dir`; empty when it fails or cannot run.
fn git_stdout(dir: &Path, args: &[&str]) -> String {
    match std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => String::new(),
    }
}

/// A revision that git cannot read as an option: non-empty, no leading `-`.
/// `base` comes from config, and these commands put it before any `--`.
fn is_safe_rev(rev: &str) -> bool {
    !rev.is_empty() && !rev.starts_with('-')
}

/// The merge-base of `base` and HEAD, else `base` itself (a shallow clone, or
/// a base with no common ancestor).
fn merge_base_or(dir: &Path, base: &str) -> String {
    debug_assert!(!base.starts_with('-'));
    let mb = git_stdout(dir, &["merge-base", base, "HEAD"]);
    let mb = mb.trim();
    if mb.is_empty() {
        base.to_string()
    } else {
        mb.to_string()
    }
}

impl GitOperations for RealGitOps {
    fn create_worktree(
        &self,
        project_path: &Path,
        task_slug: &str,
        base_branch: &str,
        worktree_dir: &str,
        branch_prefix: &str,
    ) -> Result<String> {
        let path = super::create_worktree_with_prefix(
            project_path,
            task_slug,
            base_branch,
            worktree_dir,
            branch_prefix,
        )?;
        Ok(path.to_string_lossy().to_string())
    }

    fn remove_worktree(&self, project_path: &Path, worktree_path: &str) -> Result<()> {
        let path = Path::new(worktree_path);

        // Refuse a main working tree before anything else. Under `skip_worktree`
        // a task's worktree_path *is* the project root, so this is reachable with
        // the user's own checkout as the argument. Returning Ok matches what git
        // does today; making it explicit is what keeps the error propagation
        // below honest, since otherwise every skip_worktree cleanup would report
        // a failure for an expected no-op.
        let same_as_project = match (path.canonicalize(), project_path.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        if same_as_project || super::is_main_working_tree(path) {
            return Ok(());
        }

        let output = std::process::Command::new("git")
            .current_dir(project_path)
            .args(["worktree", "remove", "--force", worktree_path])
            .output()
            .context("Failed to run `git worktree remove`")?;

        if output.status.success() {
            return Ok(());
        }

        // The removal failed, so git still has this worktree registered against a
        // path it may no longer be able to reach. Prune drops registrations whose
        // directory is gone; without it a single failed removal leaves
        // `git worktree list` wrong permanently, not just until the next attempt.
        let _ = std::process::Command::new("git")
            .current_dir(project_path)
            .args(["worktree", "prune"])
            .output();

        anyhow::bail!(
            "git worktree remove failed for '{}': {}",
            worktree_path,
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }

    fn worktree_exists(&self, project_path: &Path, task_slug: &str, worktree_dir: &str) -> bool {
        super::worktree_exists_with_dir(project_path, task_slug, worktree_dir)
    }

    fn delete_branch(&self, project_path: &Path, branch_name: &str) -> Result<()> {
        std::process::Command::new("git")
            .current_dir(project_path)
            .args(["branch", "-D", branch_name])
            .output()?;
        Ok(())
    }

    fn diff(&self, worktree_path: &Path) -> String {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["diff"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }

    fn diff_cached(&self, worktree_path: &Path) -> String {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["diff", "--cached"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }

    fn list_untracked_files(&self, worktree_path: &Path) -> String {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["ls-files", "--others", "--exclude-standard"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }

    fn diff_untracked_file(&self, worktree_path: &Path, file: &str) -> String {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["diff", "--no-index", "/dev/null", file])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }

    fn diff_stat_from_base(&self, worktree_path: &Path, base: &str) -> String {
        if !is_safe_rev(base) {
            return String::new();
        }
        let from = merge_base_or(worktree_path, base);
        git_stdout(worktree_path, &["diff", "--no-color", "--stat", &from, "--"])
    }

    fn diff_from_base(&self, worktree_path: &Path, base: &str) -> String {
        if !is_safe_rev(base) {
            return String::new();
        }
        let from = merge_base_or(worktree_path, base);
        git_stdout(worktree_path, &["diff", "--no-color", &from, "--"])
    }

    fn log_from_base(&self, worktree_path: &Path, base: &str) -> String {
        if !is_safe_rev(base) {
            return String::new();
        }
        let range = format!("{base}..HEAD");
        git_stdout(
            worktree_path,
            &["log", "--no-color", "--format=- %s%n%b", &range, "--"],
        )
    }

    fn log(&self, repo_path: &Path, limit: usize) -> String {
        let limit = limit.to_string();
        let output = std::process::Command::new("git")
            .current_dir(repo_path)
            .args([
                "log",
                "-n",
                &limit,
                "--oneline",
                "--decorate",
                "--no-color",
            ])
            .output();
        match output {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
                if text.is_empty() {
                    "(no commits)".to_string()
                } else {
                    text
                }
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if err.is_empty() {
                    "(git log failed)".to_string()
                } else {
                    err
                }
            }
            Err(e) => format!("(could not run git: {e})"),
        }
    }

    fn add_all(&self, worktree_path: &Path) -> Result<()> {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["add", "-A"])
            .output()?;
        Ok(())
    }

    fn has_changes(&self, worktree_path: &Path) -> bool {
        std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["status", "--porcelain"])
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(false)
    }

    fn commit(&self, worktree_path: &Path, message: &str) -> Result<()> {
        let output = std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["commit", "-m", message])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Only fail if it's not "nothing to commit"
            if !stderr.contains("nothing to commit") {
                anyhow::bail!("Failed to commit changes: {}", stderr);
            }
        }
        Ok(())
    }

    fn commits_ahead(&self, worktree_path: &Path, base: &str) -> Result<usize> {
        if !is_safe_rev(base) {
            anyhow::bail!("Refusing to count commits against base '{base}'");
        }
        super::commits_ahead(worktree_path, base, "HEAD")
    }

    fn push(&self, worktree_path: &Path, branch: &str, set_upstream: bool) -> Result<()> {
        let mut args = vec!["push"];
        if set_upstream {
            args.push("-u");
        }
        args.push("origin");
        args.push(branch);

        let output = std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(&args)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Failed to push branch: {}", stderr);
        }
        Ok(())
    }

    fn fetch_and_check_conflicts(&self, worktree_path: &Path) -> Result<bool> {
        // 1. Fetch latest from origin
        let fetch = std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["fetch", "origin"])
            .output()?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            anyhow::bail!("git fetch failed: {}", stderr);
        }

        // 2. Detect default branch on remote (origin/main or origin/master)
        let main_ref = if std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["rev-parse", "--verify", "origin/main"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            "origin/main"
        } else {
            "origin/master"
        };

        // 3. Virtual merge check (Git 2.38+) — does not modify working tree
        let merge_tree = std::process::Command::new("git")
            .current_dir(worktree_path)
            .args(["merge-tree", "--write-tree", "HEAD", main_ref])
            .output()?;

        // Exit 0 = clean merge, non-zero = conflicts
        Ok(!merge_tree.status.success())
    }

    fn list_files(&self, project_path: &Path) -> Vec<String> {
        std::process::Command::new("git")
            .current_dir(project_path)
            // `-z`: paths verbatim, NUL-separated. Without it git C-quotes any
            // path with a non-ASCII byte, quote or newline (`core.quotePath`),
            // and the quoted form names no file on disk.
            .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split('\0')
                    .filter(|p| !p.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn initialize_worktree(
        &self,
        project_path: &Path,
        worktree_path: &Path,
        copy_files: Option<String>,
        init_script: Option<String>,
        copy_dirs: Vec<String>,
    ) -> Vec<String> {
        super::initialize_worktree(
            project_path,
            worktree_path,
            copy_files.as_deref(),
            init_script.as_deref(),
            &copy_dirs,
        )
    }
}
