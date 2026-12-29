mod operations;
mod provider;
mod worktree;

pub use operations::*;
pub use provider::{GitProviderOperations, PullRequestState, RealGitHubOps};
pub use worktree::*;

#[cfg(feature = "test-mocks")]
pub use operations::MockGitOperations;
#[cfg(feature = "test-mocks")]
pub use provider::MockGitProviderOperations;

use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

/// Check if a path is inside a git repository
pub fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--git-dir"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Make `path` a git repository (`git init`, with the user's own default branch).
///
/// A `path` that already has a `.git` is refused: git is rejecting an existing
/// repository there (dubious ownership, a corrupt `.git`), and initialising it
/// again would not fix that.
pub fn init_repo(path: &Path) -> Result<()> {
    if path.join(".git").exists() {
        anyhow::bail!(
            "{} already has a .git that git does not accept; run `git status` there to see why",
            path.display()
        );
    }
    let output = Command::new("git")
        .current_dir(path)
        .arg("init")
        .output()
        .context("Failed to run git init")?;
    if !output.status.success() {
        anyhow::bail!(
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Get the root directory of the git repository
pub fn repo_root(path: &Path) -> Result<std::path::PathBuf> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to get git root")?;

    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();

    Ok(std::path::PathBuf::from(root))
}

/// Whether `path` is the top of a git working tree — not merely somewhere
/// inside one.
///
/// `is_git_repo` answers true anywhere below a repository, which is the wrong
/// question for a workspace: a repo directory that lost its `.git` would
/// otherwise resolve to the enclosing repository and have worktrees cut from
/// it.
pub fn is_git_toplevel(path: &Path) -> bool {
    let Ok(output) = Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let top = std::path::PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    match (top.canonicalize(), path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Get current branch name
pub fn current_branch(path: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .context("Failed to get current branch")?;

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// How many commits `branch` has that `base` does not.
pub fn commits_ahead(path: &Path, base: &str, branch: &str) -> Result<usize> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["rev-list", "--count", &format!("{base}..{branch}")])
        .output()
        .context("Failed to count commits ahead of the base branch")?;

    if !output.status.success() {
        anyhow::bail!(
            "Failed to compare '{branch}' with '{base}': {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0))
}

/// The commit HEAD currently points at, as a full SHA.
pub fn head_sha(path: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "HEAD"])
        .output()
        .context("Failed to read HEAD")?;

    if !output.status.success() {
        anyhow::bail!(
            "Failed to read HEAD: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Whether `rev` resolves to a commit in the repository at `path`.
///
/// Needed because [`diff_stat`] and [`diff_full`] only fail when git cannot be
/// *spawned*: a nonzero exit — `fatal: ambiguous argument 'main'` for a base
/// branch that does not exist — leaves stdout empty and returns `Ok("")`. A
/// caller that renders that as "no changes" is asserting something it was never
/// told, which on a review screen is a claim someone may merge on.
pub fn ref_exists(path: &Path, rev: &str) -> bool {
    Command::new("git")
        .current_dir(path)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The branch name a task's base stands for, for a caller that needs a name
/// rather than a revision: `gh pr create --base`, or comparing with the branch
/// the project checkout is on.
///
/// A base is stored as whatever the user configured, and `origin/main` is a
/// fine revision to cut a worktree from (the fetched tip). GitHub and
/// `git rev-parse --abbrev-ref HEAD` speak in branch names, so the remote part
/// is dropped here — but only when it names a real remote: `task/x` and
/// `phase-7/x` are ordinary branch names, and splitting on the first `/` would
/// mangle them. A local branch that happens to be called `origin/x` is kept.
///
/// Never fails: anything it cannot resolve (a git error, a missing directory)
/// comes back as the trimmed input.
pub fn base_branch_name(repo: &Path, base: &str) -> String {
    let base = base.trim();
    if let Some(rest) = base.strip_prefix("refs/heads/") {
        return rest.to_string();
    }
    if base.is_empty() || ref_exists(repo, &format!("refs/heads/{base}")) {
        return base.to_string();
    }
    let unqualified = base
        .strip_prefix("refs/remotes/")
        .or_else(|| base.strip_prefix("remotes/"))
        .unwrap_or(base);

    let remotes = match git_noninteractive(repo, &["remote"]) {
        Ok(out) if out.status.success() => stdout_trimmed(&out),
        _ => return base.to_string(),
    };
    remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            unqualified
                .strip_prefix(r)
                .and_then(|rest| rest.strip_prefix('/'))
                .filter(|rest| !rest.is_empty())
                .map(|rest| (r.len(), rest))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| base.to_string())
}

/// Get the diff between two branches (stat format)
pub fn diff_stat(path: &Path, base: &str, target: &str) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["diff", base, target, "--stat"])
        .output()
        .context("Failed to get diff")?;

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Get the full diff between two branches
pub fn diff_full(path: &Path, base: &str, target: &str) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["diff", base, target])
        .output()
        .context("Failed to get diff")?;

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Merge a branch into the current branch
pub fn merge_branch(path: &Path, branch: &str, message: &str) -> Result<()> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["merge", branch, "--no-ff", "-m", message])
        .output()
        .context("Failed to merge branch")?;

    if !output.status.success() {
        // A conflicted merge leaves MERGE_HEAD and a half-written index behind.
        // Leaving that for the user to find is how a failed automatic merge
        // turns into a repository nobody can explain — every later git command
        // in the project root reports a merge in progress.
        let _ = Command::new("git")
            .current_dir(path)
            .args(["merge", "--abort"])
            .output();
        anyhow::bail!("Merge failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    Ok(())
}

/// What happened when a task branch was merged into its base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The merge commit was made.
    Merged,
    /// The branch has no commits the base does not already have, so there is
    /// nothing to land.
    ///
    /// Distinguished from [`Merged`](Self::Merged) because `git merge` reports
    /// success for this case — "Already up to date", exit 0 — and a caller that
    /// believes it would conclude the work is safely on the base branch. It is
    /// not: the usual cause is an agent that wrote files and never committed
    /// them, so the work exists only in the worktree's working directory, which
    /// is about to be deleted.
    NothingToMerge,
    /// The branches conflict. Nothing was changed; the files are the ones the
    /// virtual merge reported.
    Conflicts(Vec<String>),
    /// The merge was not attempted, because the working tree is not in a state
    /// where merging into it would be safe. Carries the reason, for a user.
    Refused(String),
}

/// Merge a task branch into `base` in the project's own working tree.
///
/// Merging needs a working tree, and the project root is the only one that
/// belongs to `base`. That makes this the one agtx operation that writes to the
/// user's own checkout, so it is deliberately narrow: it merges when the
/// checkout is *already* on `base` with no tracked modifications, and refuses
/// otherwise rather than stashing, switching branches, or moving HEAD out from
/// under whatever the user is doing.
///
/// The alternatives were considered and are worse. `git fetch . branch:base`
/// needs no working tree but git refuses it while `base` is checked out, which
/// is the normal case here. `git update-ref` evades that check but leaves the
/// user's index disagreeing with HEAD — the working tree silently reads as
/// "everything deleted". A detached integration worktree merges cleanly but
/// then faces the same problem moving `base` to the result.
///
/// Untracked files are not part of the gate: they do not block a merge, and the
/// project root always has some (worktrees live under `.agtx/`). git refuses on
/// its own if the merge would overwrite one, and that arrives as `Refused`.
pub fn merge_task_branch(
    project_path: &Path,
    base: &str,
    branch: &str,
    message: &str,
) -> Result<MergeOutcome> {
    let current = current_branch(project_path)?;
    if current != base {
        return Ok(MergeOutcome::Refused(format!(
            "project checkout is on '{current}', not the base branch '{base}'"
        )));
    }

    let dirty = Command::new("git")
        .current_dir(project_path)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .context("Failed to check the project working tree")?;
    if !dirty.stdout.is_empty() {
        return Ok(MergeOutcome::Refused(format!(
            "project checkout has uncommitted changes on '{base}'"
        )));
    }

    // A branch with nothing on it is not a merge, whatever git's exit status
    // says. Reported rather than performed, because the caller's next step is
    // to delete the worktree and an empty branch means the work — if there is
    // any — is still sitting in it uncommitted.
    if commits_ahead(project_path, base, branch)? == 0 {
        return Ok(MergeOutcome::NothingToMerge);
    }

    // Ask before acting: `git merge` on a conflict leaves the working tree mid-
    // merge, and this is the user's checkout. The virtual merge touches nothing
    // and names the files, which is what the agent needs to resolve them.
    let (conflicts, files) = check_merge_conflicts(project_path, base, branch)?;
    if conflicts {
        return Ok(MergeOutcome::Conflicts(files));
    }

    // The check above is not a guarantee — the branch can move between the two
    // commands — so a merge that fails anyway is aborted and reported as a
    // conflict rather than trusted to have left nothing behind.
    match merge_branch(project_path, branch, message) {
        Ok(()) => Ok(MergeOutcome::Merged),
        Err(e) => {
            let (conflicts, files) =
                check_merge_conflicts(project_path, base, branch).unwrap_or((false, Vec::new()));
            if conflicts {
                Ok(MergeOutcome::Conflicts(files))
            } else {
                Ok(MergeOutcome::Refused(e.to_string()))
            }
        }
    }
}

/// Check if merging a branch into the base branch would produce conflicts.
/// Uses `git merge-tree --write-tree` (Git 2.38+) for a non-destructive check.
/// Returns Ok((has_conflicts, conflicting_files)).
pub fn check_merge_conflicts(path: &Path, base: &str, branch: &str) -> Result<(bool, Vec<String>)> {
    let output = Command::new("git")
        .current_dir(path)
        .args(["merge-tree", "--write-tree", base, branch])
        .output()
        .context("Failed to run git merge-tree")?;

    if output.status.success() {
        return Ok((false, vec![]));
    }

    // Non-zero exit: parse structured output for conflicting files.
    // git merge-tree outputs lines like "100644 <hash> <stage> <tab><filename>"
    // where stage 1/2/3 indicates conflict (base/ours/theirs).
    // This format is locale-independent (unlike the human-readable CONFLICT messages).
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut seen = std::collections::HashSet::new();
    let conflicting_files: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            // Match lines like: "100644 abc123 1\tpath/to/file" or "100644 abc123 2\tpath/to/file"
            let parts: Vec<&str> = line.splitn(4, |c: char| c.is_whitespace()).collect();
            if parts.len() == 4 {
                let stage = parts[2];
                if matches!(stage, "1" | "2" | "3") {
                    let filename = parts[3].trim();
                    if !filename.is_empty() && seen.insert(filename.to_string()) {
                        return Some(filename.to_string());
                    }
                }
            }
            None
        })
        .collect();

    Ok((true, conflicting_files))
}

/// Delete a branch
pub fn delete_branch(path: &Path, branch: &str, force: bool) -> Result<()> {
    let flag = if force { "-D" } else { "-d" };

    Command::new("git")
        .current_dir(path)
        .args(["branch", flag, branch])
        .output()
        .context("Failed to delete branch")?;

    Ok(())
}

/// What bringing one repository up to date with its remote did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Fetched; the local base branch already had everything its upstream has.
    UpToDate,
    /// Fetched, and the local base branch was fast-forwarded by this many commits.
    FastForwarded(usize),
    /// Fetched, but the local base branch was left where it was. Carries the
    /// reason, for a user: off the base branch, uncommitted changes, diverged.
    FetchedOnly(String),
    /// Nothing was attempted: no remote to fetch from, or no base branch.
    Skipped(String),
    /// The fetch itself failed (network, authentication). Carries git's message.
    Failed(String),
}

/// Run git in `path` with no terminal to prompt on.
///
/// A fetch that wants a password would otherwise wait forever on a background
/// thread nobody can type into. `GIT_TERMINAL_PROMPT=0` stops git's own prompt,
/// `BatchMode=yes` stops ssh's (left alone when the user set `GIT_SSH_COMMAND`
/// themselves), and stdin is closed.
fn git_noninteractive(path: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(path)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    cmd.output()
        .with_context(|| format!("Failed to run git {}", args.join(" ")))
}

fn stdout_trimmed(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The line of git's stderr worth showing a user: the first `fatal:`/`error:`
/// line, else the last non-empty one.
fn stderr_summary(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines
        .iter()
        .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .or(lines.last())
        .map(|l| l.to_string())
        .unwrap_or_else(|| format!("git exited with {}", out.status))
}

/// The upstream `base` follows and the remote to fetch it from:
/// `(remote, upstream_ref)`, e.g. `("origin", "origin/main")`.
///
/// The configured upstream (`branch.<base>.remote` / `<base>@{u}`) wins; with
/// none, `origin/<base>` when an `origin` remote exists. The remote name comes
/// from config rather than splitting the ref, since a remote name may contain
/// `/`.
fn sync_upstream(path: &Path, base: &str) -> Result<Option<(String, String)>> {
    let remote = git_noninteractive(path, &["config", &format!("branch.{base}.remote")])?;
    let upstream = git_noninteractive(
        path,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &format!("{base}@{{u}}")],
    )?;
    let remote_name = stdout_trimmed(&remote);
    let upstream_ref = stdout_trimmed(&upstream);
    if remote.status.success()
        && upstream.status.success()
        && !remote_name.is_empty()
        && remote_name != "."
        && !upstream_ref.is_empty()
    {
        return Ok(Some((remote_name, upstream_ref)));
    }

    let remotes = git_noninteractive(path, &["remote"])?;
    let has_origin = String::from_utf8_lossy(&remotes.stdout)
        .lines()
        .any(|l| l.trim() == "origin");
    Ok(has_origin.then(|| ("origin".to_string(), format!("origin/{base}"))))
}

/// Whether some worktree of the repository has `base` checked out.
fn branch_checked_out_anywhere(path: &Path, base: &str) -> Result<bool> {
    let out = git_noninteractive(path, &["worktree", "list", "--porcelain"])?;
    let wanted = format!("branch refs/heads/{base}");
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim() == wanted))
}

fn rev_parse(path: &Path, rev: &str) -> Result<String> {
    let out = git_noninteractive(path, &["rev-parse", "--verify", "--quiet", rev])?;
    if !out.status.success() {
        anyhow::bail!("'{rev}' does not resolve to a commit");
    }
    Ok(stdout_trimmed(&out))
}

/// Fetch the repository at `path` from its remote and fast-forward its local
/// `base` branch, when that is safe.
///
/// The fetch always happens (it touches only remote-tracking refs). Moving
/// `base` follows the same rule as [`merge_task_branch`], the other operation
/// that writes to the user's checkout, and is stricter still: fast-forward
/// only — never a merge commit, a rebase, a stash or a branch switch.
///
/// - **On `base`, no tracked modifications** — `git merge --ff-only`. git
///   refuses on its own if an untracked file would be overwritten, and that
///   arrives as `FetchedOnly`.
/// - **`base` not checked out in any worktree** — the ref is moved with a
///   compare-and-swap `git update-ref`. No index belongs to it, so nothing can
///   come to disagree with it.
/// - **Anything else** — `base` checked out in another worktree, uncommitted
///   changes, local commits the upstream lacks — fetch only, with the reason.
///
/// Local commits *ahead* of the upstream with nothing behind are `UpToDate`:
/// publishing them is not this function's business.
pub fn sync_repo(path: &Path, base: &str) -> Result<SyncOutcome> {
    if rev_parse(path, &format!("refs/heads/{base}")).is_err() {
        return Ok(SyncOutcome::Skipped(format!("no local branch '{base}'")));
    }
    let Some((remote, upstream)) = sync_upstream(path, base)? else {
        return Ok(SyncOutcome::Skipped("no remote".to_string()));
    };

    let fetch = git_noninteractive(path, &["fetch", "--prune", "--quiet", &remote])?;
    if !fetch.status.success() {
        return Ok(SyncOutcome::Failed(stderr_summary(&fetch)));
    }

    let Ok(new) = rev_parse(path, &upstream) else {
        return Ok(SyncOutcome::FetchedOnly(format!("no '{upstream}' on the remote")));
    };

    let behind = commits_ahead(path, base, &upstream)?;
    if behind == 0 {
        return Ok(SyncOutcome::UpToDate);
    }
    if commits_ahead(path, &upstream, base)? > 0 {
        return Ok(SyncOutcome::FetchedOnly(format!(
            "'{base}' has diverged from '{upstream}'"
        )));
    }

    let current = current_branch(path)?;
    if current != base {
        if branch_checked_out_anywhere(path, base)? {
            return Ok(SyncOutcome::FetchedOnly(format!(
                "'{base}' is checked out in another worktree"
            )));
        }
        let old = rev_parse(path, &format!("refs/heads/{base}"))?;
        let update = git_noninteractive(
            path,
            &[
                "update-ref",
                "-m",
                &format!("agtx sync: fast-forward to {upstream}"),
                &format!("refs/heads/{base}"),
                &new,
                &old,
            ],
        )?;
        if !update.status.success() {
            return Ok(SyncOutcome::FetchedOnly(stderr_summary(&update)));
        }
        return Ok(SyncOutcome::FastForwarded(behind));
    }

    let dirty = git_noninteractive(path, &["status", "--porcelain", "--untracked-files=no"])?;
    if !dirty.stdout.is_empty() {
        return Ok(SyncOutcome::FetchedOnly(format!(
            "uncommitted changes on '{base}'"
        )));
    }

    let merge = git_noninteractive(path, &["merge", "--ff-only", "--quiet", &upstream])?;
    if !merge.status.success() {
        return Ok(SyncOutcome::FetchedOnly(stderr_summary(&merge)));
    }
    Ok(SyncOutcome::FastForwarded(behind))
}
