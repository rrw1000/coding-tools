use crate::isolate::runner::ExtraMount;
use crate::project::ResolvedAgentInstance;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Filename inside `.git/` where the agent's prepared commit message is saved.
pub const COMMIT_MSG_FILENAME: &str = "AI_AGENT_COMMIT_MSG";

/// Relative path inside a git repository where `ai swarm` commits each run's `project.yaml`.
pub const SWARM_PROJECT_REL_PATH: &str = ".swarm/project.yaml";

/// Snapshot of git working tree state for the target working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    /// Whether `cwd` is inside a git repository and `git` is available on the host.
    pub is_git_repo: bool,
    /// Resolved git metadata directory (e.g. `<repo>/.git`), when `is_git_repo` is true.
    pub git_dir: Option<PathBuf>,
    /// Current `HEAD` commit hash if the repository has at least one commit.
    pub head: Option<String>,
    /// Output of `git status --short -- .`.
    pub status_short: String,
    /// Output of `git diff --stat` relative to `HEAD` (or working tree for unborn repos).
    pub diff_stat: String,
}

impl WorktreeSnapshot {
    /// Returns `true` if there are any modified, staged, or untracked files in `cwd`.
    pub fn has_changes(&self) -> bool {
        !self.status_short.trim().is_empty()
    }
}

/// Inspects the working tree between autonomous iterations (mockable in tests).
pub trait WorktreeInspector {
    fn snapshot(&self, cwd: &Path) -> WorktreeSnapshot;
}

/// Host-side git inspector that shells out to `git -C <cwd>`.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitWorktreeInspector;

impl WorktreeInspector for GitWorktreeInspector {
    fn snapshot(&self, cwd: &Path) -> WorktreeSnapshot {
        let Some(raw_git_dir) = run_git_stdout(cwd, &["rev-parse", "--git-dir"]) else {
            return WorktreeSnapshot::default();
        };
        let trimmed = raw_git_dir.trim();
        if trimmed.is_empty() {
            return WorktreeSnapshot::default();
        }
        let git_dir_path = PathBuf::from(trimmed);
        let git_dir = if git_dir_path.is_absolute() {
            git_dir_path
        } else {
            cwd.join(git_dir_path)
        };

        let head = run_git_stdout(cwd, &["rev-parse", "--verify", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let status_short = run_git_stdout(cwd, &["status", "--short", "--", "."])
            .unwrap_or_default()
            .trim_end()
            .to_string();

        let diff_stat = if head.is_some() {
            run_git_stdout(cwd, &["diff", "--stat", "HEAD", "--", "."])
        } else {
            run_git_stdout(cwd, &["diff", "--stat", "--", "."])
        }
        .unwrap_or_default()
        .trim_end()
        .to_string();

        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(git_dir),
            head,
            status_short,
            diff_stat,
        }
    }
}

fn run_git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Writes the prepared commit message to `<git_dir>/AI_AGENT_COMMIT_MSG`.
pub fn write_commit_message(git_dir: &Path, message: &str) -> Result<PathBuf> {
    let path = git_dir.join(COMMIT_MSG_FILENAME);
    let mut normalized = message.replace("\r\n", "\n").trim().to_string();
    normalized.push('\n');
    fs::write(&path, normalized.as_bytes()).with_context(|| {
        format!(
            "failed to write prepared commit message to '{}'",
            path.display()
        )
    })?;
    Ok(path)
}

/// Stages all changes under `cwd` and commits them using the message stored at `commit_msg_path`.
pub fn stage_and_commit(cwd: &Path, commit_msg_path: &Path) -> Result<String> {
    let add_out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["add", "-A", "--", "."])
        .output()
        .context("failed to run 'git add'")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        bail!("git add failed: {}", stderr.trim());
    }

    let commit_out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .arg("commit")
        .arg("-F")
        .arg(commit_msg_path)
        .output()
        .context("failed to run 'git commit'")?;
    if !commit_out.status.success() {
        let stderr = String::from_utf8_lossy(&commit_out.stderr);
        let stdout = String::from_utf8_lossy(&commit_out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("git commit failed: {}", detail);
    }

    Ok(String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string())
}

/// What set of changes `ai review` is reviewing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewScope {
    /// Uncommitted changes in the working tree (staged, unstaged, or untracked).
    WorkingTree,
    /// Changes relative to an explicit git base ref (via `--base <REF>`).
    SinceBase(String),
    /// The latest commit (`HEAD`) when the working tree is clean.
    LatestCommit(String),
    /// General review of the directory (not a git repo or an empty unborn repository).
    Directory,
}

impl ReviewScope {
    /// Human-readable description of the review target scope.
    pub fn description(&self) -> String {
        match self {
            ReviewScope::WorkingTree => "uncommitted working tree changes".to_string(),
            ReviewScope::SinceBase(base) => format!("changes since '{base}'"),
            ReviewScope::LatestCommit(rev) => format!("latest commit ({rev})"),
            ReviewScope::Directory => "working directory".to_string(),
        }
    }
}

/// Host-side git context gathered for `ai review`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewGitContext {
    pub is_git_repo: bool,
    pub scope: ReviewScope,
    pub head: Option<String>,
    pub status_short: String,
    pub commits: String,
    pub diff_stat: String,
    pub diff: String,
    pub untracked_files: Vec<String>,
}

impl Default for ReviewGitContext {
    fn default() -> Self {
        Self {
            is_git_repo: false,
            scope: ReviewScope::Directory,
            head: None,
            status_short: String::new(),
            commits: String::new(),
            diff_stat: String::new(),
            diff: String::new(),
            untracked_files: Vec::new(),
        }
    }
}

/// Inspects git history and diffs for `ai review` (mockable in tests).
pub trait ReviewContextInspector {
    fn inspect(&self, cwd: &Path, base_ref: Option<&str>) -> Result<ReviewGitContext>;
}

/// Host-side git inspector for `ai review` that shells out to `git -C <cwd>`.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitReviewInspector;

impl ReviewContextInspector for GitReviewInspector {
    fn inspect(&self, cwd: &Path, base_ref: Option<&str>) -> Result<ReviewGitContext> {
        let Some(raw_git_dir) = run_git_stdout(cwd, &["rev-parse", "--git-dir"]) else {
            if let Some(base) = base_ref {
                bail!(
                    "--base '{}' requires '{}' to be inside a git repository",
                    base,
                    cwd.display()
                );
            }
            return Ok(ReviewGitContext::default());
        };
        if raw_git_dir.trim().is_empty() {
            if let Some(base) = base_ref {
                bail!(
                    "--base '{}' requires '{}' to be inside a git repository",
                    base,
                    cwd.display()
                );
            }
            return Ok(ReviewGitContext::default());
        }

        let head = run_git_stdout(cwd, &["rev-parse", "--verify", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let status_short = run_git_stdout(cwd, &["status", "--short", "--", "."])
            .unwrap_or_default()
            .trim_end()
            .to_string();

        let untracked_files: Vec<String> =
            run_git_stdout(cwd, &["ls-files", "--others", "--exclude-standard", "--", "."])
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect();

        if let Some(base) = base_ref {
            let trimmed_base = base.trim();
            if trimmed_base.is_empty() {
                bail!("--base ref cannot be empty");
            }
            let verify_arg = format!("{trimmed_base}^{{commit}}");
            if run_git_stdout(cwd, &["rev-parse", "--verify", &verify_arg]).is_none() {
                bail!(
                    "git ref '{}' does not exist in '{}'",
                    trimmed_base,
                    cwd.display()
                );
            }

            let diff_base = if head.is_some() {
                run_git_stdout(cwd, &["merge-base", trimmed_base, "HEAD"])
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| trimmed_base.to_string())
            } else {
                trimmed_base.to_string()
            };

            let commits = if head.is_some() {
                let range = format!("{trimmed_base}..HEAD");
                run_git_stdout(cwd, &["log", "--oneline", &range, "--", "."])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string()
            } else {
                String::new()
            };

            let diff_stat = run_git_stdout(cwd, &["diff", "--stat", &diff_base, "--", "."])
                .unwrap_or_default()
                .trim_end()
                .to_string();

            let diff = run_git_stdout(cwd, &["diff", &diff_base, "--", "."])
                .unwrap_or_default()
                .trim_end()
                .to_string();

            return Ok(ReviewGitContext {
                is_git_repo: true,
                scope: ReviewScope::SinceBase(trimmed_base.to_string()),
                head,
                status_short,
                commits,
                diff_stat,
                diff,
                untracked_files,
            });
        }

        if !status_short.is_empty() {
            let (diff_stat, diff) = if head.is_some() {
                let stat = run_git_stdout(cwd, &["diff", "--stat", "HEAD", "--", "."])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string();
                let patch = run_git_stdout(cwd, &["diff", "HEAD", "--", "."])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string();
                (stat, patch)
            } else {
                let staged_stat = run_git_stdout(cwd, &["diff", "--cached", "--stat", "--", "."])
                    .unwrap_or_default();
                let unstaged_stat =
                    run_git_stdout(cwd, &["diff", "--stat", "--", "."]).unwrap_or_default();
                let staged_patch =
                    run_git_stdout(cwd, &["diff", "--cached", "--", "."]).unwrap_or_default();
                let unstaged_patch =
                    run_git_stdout(cwd, &["diff", "--", "."]).unwrap_or_default();
                (
                    join_non_empty(&[staged_stat.trim_end(), unstaged_stat.trim_end()]),
                    join_non_empty(&[staged_patch.trim_end(), unstaged_patch.trim_end()]),
                )
            };

            return Ok(ReviewGitContext {
                is_git_repo: true,
                scope: ReviewScope::WorkingTree,
                head,
                status_short,
                commits: String::new(),
                diff_stat,
                diff,
                untracked_files,
            });
        }

        if let Some(ref head_sha) = head {
            let short_head = run_git_stdout(cwd, &["rev-parse", "--short", "HEAD"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| head_sha.chars().take(7).collect());

            let commits = run_git_stdout(cwd, &["log", "-n", "1", "--oneline", "HEAD"])
                .unwrap_or_default()
                .trim_end()
                .to_string();
            let diff_stat =
                run_git_stdout(cwd, &["show", "--stat", "--format=medium", "HEAD", "--", "."])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string();
            let diff = run_git_stdout(cwd, &["show", "--format=", "--patch", "HEAD", "--", "."])
                .unwrap_or_default()
                .trim_end()
                .to_string();

            return Ok(ReviewGitContext {
                is_git_repo: true,
                scope: ReviewScope::LatestCommit(short_head),
                head,
                status_short,
                commits,
                diff_stat,
                diff,
                untracked_files,
            });
        }

        Ok(ReviewGitContext {
            is_git_repo: true,
            scope: ReviewScope::Directory,
            head: None,
            status_short,
            commits: String::new(),
            diff_stat: String::new(),
            diff: String::new(),
            untracked_files,
        })
    }
}

fn join_non_empty(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

static SWARM_GIT_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Validated git repository metadata required to launch a coordinated `ai swarm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepoInfo {
    /// Canonical path to the repository top-level directory.
    pub repo_root: PathBuf,
    /// Canonical path to the shared `.git` common directory (`git rev-parse --git-common-dir`).
    pub git_common_dir: PathBuf,
    /// Full `HEAD` commit SHA that swarm agent branches fork from.
    pub base_head: String,
    /// Short `HEAD` commit SHA for display.
    pub base_head_short: String,
    /// Current branch name of the host repository, if attached to a branch.
    pub base_branch: Option<String>,
    /// Whether the host working tree had uncommitted changes when the swarm started.
    pub initially_dirty: bool,
}

impl GitRepoInfo {
    /// Returns a copy of this repository metadata with `base_head` / `base_head_short` updated
    /// (for example after committing `.swarm/project.yaml` onto the target branch).
    pub fn with_base_head(&self, base_head: String, base_head_short: String) -> Self {
        let mut next = self.clone();
        next.base_head = base_head;
        next.base_head_short = base_head_short;
        next
    }
}

/// Validates that `branch` is a safe, well-formed git local branch name (matching
/// `git check-ref-format --branch`).
pub fn validate_branch_name(branch: &str) -> Result<()> {
    if branch.is_empty() {
        bail!("git branch name cannot be empty");
    }
    if branch.trim() != branch {
        bail!(
            "invalid git branch name '{}': cannot have leading or trailing whitespace",
            branch
        );
    }
    if branch.starts_with('-') {
        bail!(
            "invalid git branch name '{}': cannot start with '-'",
            branch
        );
    }
    if branch == "@" || branch == "HEAD" {
        bail!("invalid git branch name '{}'", branch);
    }
    if branch.starts_with('/') || branch.ends_with('/') || branch.contains("//") {
        bail!(
            "invalid git branch name '{}': cannot start/end with '/' or contain '//'",
            branch
        );
    }
    if branch.contains("..") || branch.contains("@{") {
        bail!(
            "invalid git branch name '{}': cannot contain '..' or '@{{'",
            branch
        );
    }
    if branch.bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        bail!(
            "invalid git branch name '{}': contains whitespace, control, or forbidden git ref characters",
            branch
        );
    }
    for component in branch.split('/') {
        if component.is_empty()
            || component.starts_with('.')
            || component.ends_with('.')
            || component.ends_with(".lock")
        {
            bail!(
                "invalid git branch name '{}': invalid path component '{}'",
                branch,
                component
            );
        }
    }
    Ok(())
}

/// Returns `true` if `workdir` currently has an in-progress git merge (`MERGE_HEAD` exists).
pub fn is_merge_in_progress(workdir: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--verify", "-q", "MERGE_HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Returns the list of currently unmerged (conflicted) paths in `workdir`.
pub fn conflicted_files(workdir: &Path) -> Vec<String> {
    run_git_stdout(workdir, &["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Returns `true` if `ancestor` is an ancestor of (or equal to) `descendant` in `workdir`.
pub fn is_git_ancestor(workdir: &Path, ancestor: &str, descendant: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .is_ok_and(|s| s.success())
}

/// Finds the worktree path where local branch `branch` is currently checked out, if any.
pub fn find_worktree_for_branch(repo_root: &Path, branch: &str) -> Option<PathBuf> {
    let raw = run_git_stdout(repo_root, &["worktree", "list", "--porcelain"])?;
    let target_ref = format!("refs/heads/{branch}");
    let mut current_wt: Option<PathBuf> = None;
    for line in raw.lines() {
        if line.trim().is_empty() {
            current_wt = None;
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            current_wt = Some(PathBuf::from(path));
        } else if let Some(br) = line.strip_prefix("branch ") {
            if br.trim() == target_ref {
                return current_wt;
            }
        }
    }
    None
}

/// Git branch/coordination metadata injected into a swarm agent's prompt and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmGitContext {
    /// Full base commit SHA that this swarm run branched from.
    pub base_commit: String,
    /// Short base commit SHA for display in prompts.
    pub base_commit_short: String,
    /// This agent's dedicated branch name (`None` for read-only agents).
    pub branch: Option<String>,
    /// `(teammate_name, branch_name)` pairs for writable teammates in this swarm.
    pub teammate_branches: Vec<(String, String)>,
    /// Optional configured target branch into which completed swarm branches will be merged.
    pub target_branch: Option<String>,
}

/// Per-agent git workspace assignment within a swarm run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmAgentGitWorkspace {
    pub agent_name: String,
    /// Working directory mounted into this agent's container (isolated worktree for writable
    /// agents; `repo_root` mounted read-only for `readonly: true` agents).
    pub workdir: PathBuf,
    /// Dedicated git branch checked out in `workdir` (`None` for read-only agents).
    pub branch: Option<String>,
    /// Whether this agent's workspace is read-only.
    pub readonly: bool,
}

/// Complete git coordination plan (real or dry-run) for an `ai swarm` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmGitPlan {
    pub run_id: String,
    pub repo: GitRepoInfo,
    pub worktrees_root: PathBuf,
    /// Directory mounted read-only for the coordinator and `readonly: true` workers.
    /// Defaults to `repo.repo_root`, or points to a detached worktree checked out at
    /// `repo.base_head` when the host working tree is on a different commit or dirty.
    pub readonly_root: PathBuf,
    pub workspaces: Vec<SwarmAgentGitWorkspace>,
    pub target_branch: Option<String>,
}

/// Final summary for a writable agent's git branch after worktree cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmBranchOutcome {
    pub agent_name: String,
    pub branch: String,
    /// `true` if the branch has at least one commit ahead of `base_head` and was kept in the repo.
    pub kept: bool,
    pub commit_count: usize,
    pub commits_oneline: String,
    pub diff_stat: String,
    /// `true` if leftover uncommitted edits in the worktree were auto-committed before cleanup.
    pub auto_committed_worktree: bool,
}

/// Live per-agent git worktrees for an active `ai swarm` run.
///
/// Automatically cleans up temporary worktree checkouts on drop while preserving any agent
/// branches that contain commits.
pub struct SwarmGitGuard {
    plan: SwarmGitPlan,
    readonly_worktree: Option<PathBuf>,
    created_worktrees: Vec<(PathBuf, String)>,
    cleaned_up: bool,
}

/// Validates that `cwd` is inside a git repository with at least one commit so swarm agents
/// can create isolated branches/worktrees and coordinate via git.
pub fn ensure_git_repository(cwd: &Path) -> Result<GitRepoInfo> {
    let Some(raw_top) = run_git_stdout(cwd, &["rev-parse", "--show-toplevel"]) else {
        bail!(
            "'{}' is not inside a git repository; 'ai swarm' requires a git repository so agents can coordinate via git",
            cwd.display()
        );
    };
    let top_trimmed = raw_top.trim();
    if top_trimmed.is_empty() {
        bail!(
            "'{}' is not inside a git repository; 'ai swarm' requires a git repository so agents can coordinate via git",
            cwd.display()
        );
    }
    let repo_root = fs::canonicalize(top_trimmed).unwrap_or_else(|_| PathBuf::from(top_trimmed));

    let Some(raw_common) = run_git_stdout(&repo_root, &["rev-parse", "--git-common-dir"]) else {
        bail!(
            "failed to locate git common directory for '{}'",
            repo_root.display()
        );
    };
    let common_path = PathBuf::from(raw_common.trim());
    let abs_common = if common_path.is_absolute() {
        common_path
    } else {
        repo_root.join(common_path)
    };
    let git_common_dir = fs::canonicalize(&abs_common).unwrap_or(abs_common);

    let Some(base_head) = run_git_stdout(&repo_root, &["rev-parse", "--verify", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "git repository at '{}' has no commits yet; create an initial commit before running 'ai swarm' so agents can branch and coordinate via git",
            repo_root.display()
        );
    };

    let base_head_short = run_git_stdout(&repo_root, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| base_head.chars().take(7).collect());

    let base_branch = run_git_stdout(&repo_root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let initially_dirty = run_git_stdout(&repo_root, &["status", "--short", "--", "."])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    Ok(GitRepoInfo {
        repo_root,
        git_common_dir,
        base_head,
        base_head_short,
        base_branch,
        initially_dirty,
    })
}

fn format_utc_run_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC calendar date from Unix days).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

fn branch_exists(repo_root: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .status()
        .is_ok_and(|s| s.success())
}

fn branch_prefix_exists(repo_root: &Path, prefix: &str) -> bool {
    run_git_stdout(
        repo_root,
        &["for-each-ref", "--count=1", "--format=%(refname)", &format!("refs/heads/{prefix}")],
    )
    .is_some_and(|s| !s.trim().is_empty())
}

fn allocate_unique_dynamic_run_id(repo_root: &Path) -> String {
    let base_stamp = format_utc_run_stamp();
    for attempt in 0..1000u64 {
        let candidate = if attempt == 0 {
            base_stamp.clone()
        } else {
            let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
            format!("{base_stamp}-{seq}")
        };
        if !branch_prefix_exists(repo_root, &format!("swarm/{candidate}/")) {
            return candidate;
        }
    }
    let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{base_stamp}-{}-{seq}", std::process::id())
}

fn allocate_unique_run_id(repo_root: &Path, instances: &[ResolvedAgentInstance]) -> String {
    let base_stamp = format_utc_run_stamp();
    for attempt in 0..1000u64 {
        let candidate = if attempt == 0 {
            base_stamp.clone()
        } else {
            let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
            format!("{base_stamp}-{seq}")
        };
        let collides = instances
            .iter()
            .filter(|i| !i.readonly)
            .any(|i| branch_exists(repo_root, &format!("swarm/{candidate}/{}", i.name)));
        if !collides {
            return candidate;
        }
    }
    let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{base_stamp}-{}-{seq}", std::process::id())
}

impl SwarmGitPlan {
    /// Builds a per-agent git worktree and branch plan without creating any worktrees on disk.
    pub fn build(repo: GitRepoInfo, instances: &[ResolvedAgentInstance]) -> Self {
        let run_id = allocate_unique_run_id(&repo.repo_root, instances);
        let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let worktrees_root = std::env::temp_dir().join(format!(
            "ai-swarm-{}-{run_id}-{seq}",
            std::process::id()
        ));

        let workspaces = instances
            .iter()
            .map(|inst| {
                if inst.readonly {
                    SwarmAgentGitWorkspace {
                        agent_name: inst.name.clone(),
                        workdir: repo.repo_root.clone(),
                        branch: None,
                        readonly: true,
                    }
                } else {
                    SwarmAgentGitWorkspace {
                        agent_name: inst.name.clone(),
                        workdir: worktrees_root.join(&inst.name),
                        branch: Some(format!("swarm/{run_id}/{}", inst.name)),
                        readonly: false,
                    }
                }
            })
            .collect();

        let readonly_root = repo.repo_root.clone();
        Self {
            run_id,
            repo,
            worktrees_root,
            readonly_root,
            workspaces,
            target_branch: None,
        }
    }

    /// Builds an empty dynamic git coordination plan for a coordinator-managed swarm where
    /// worker workspaces/branches are allocated on demand as the coordinator starts agents.
    pub fn build_dynamic(repo: GitRepoInfo, target_branch: Option<String>) -> Self {
        let run_id = allocate_unique_dynamic_run_id(&repo.repo_root);
        let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let worktrees_root = std::env::temp_dir().join(format!(
            "ai-swarm-{}-{run_id}-{seq}",
            std::process::id()
        ));
        let readonly_root = repo.repo_root.clone();

        Self {
            run_id,
            repo,
            worktrees_root,
            readonly_root,
            workspaces: Vec::new(),
            target_branch,
        }
    }

    /// Attaches an optional target merge branch to this plan.
    pub fn with_target_branch(mut self, target_branch: Option<String>) -> Self {
        self.target_branch = target_branch;
        self
    }

    /// Returns extra read-only bind mounts needed for a read-only agent (such as the coordinator)
    /// running at `self.readonly_root`.
    pub fn extra_mounts_for_readonly_root(&self) -> Vec<ExtraMount> {
        if self.repo.git_common_dir.starts_with(&self.readonly_root) {
            return Vec::new();
        }
        vec![ExtraMount {
            source: self.repo.git_common_dir.clone(),
            target: self.repo.git_common_dir.clone(),
            readonly: true,
        }]
    }

    /// Returns the number of commits `branch` has ahead of `self.repo.base_head`.
    pub fn commit_count_ahead(&self, branch: &str) -> usize {
        let range = format!("{}..{branch}", self.repo.base_head);
        run_git_stdout(&self.repo.repo_root, &["rev-list", "--count", &range])
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Returns the workspace assigned to `agent_name`, if present in this plan.
    pub fn workspace_for(&self, agent_name: &str) -> Option<&SwarmAgentGitWorkspace> {
        self.workspaces.iter().find(|w| w.agent_name == agent_name)
    }

    /// Builds the `SwarmGitContext` (own branch + writable teammate branches) for `agent_name`.
    pub fn git_context_for(&self, agent_name: &str) -> SwarmGitContext {
        let branch = self
            .workspace_for(agent_name)
            .and_then(|w| w.branch.clone());
        let teammate_branches = self
            .workspaces
            .iter()
            .filter(|w| w.agent_name != agent_name)
            .filter_map(|w| w.branch.as_ref().map(|b| (w.agent_name.clone(), b.clone())))
            .collect();
        SwarmGitContext {
            base_commit: self.repo.base_head.clone(),
            base_commit_short: self.repo.base_head_short.clone(),
            branch,
            teammate_branches,
            target_branch: self.target_branch.clone(),
        }
    }

    /// Returns extra bind mounts required so `git` works inside `agent_name`'s container.
    ///
    /// Writable agents run in a separate git worktree whose `.git` file points back to
    /// `repo.git_common_dir`, so `git_common_dir` is mounted read-write at the same path.
    /// Read-only agents mount `git_common_dir` read-only only if it lies outside `workdir`
    /// (for example when the user's project directory is itself a linked worktree).
    pub fn extra_mounts_for(&self, agent_name: &str) -> Vec<ExtraMount> {
        let Some(ws) = self.workspace_for(agent_name) else {
            return Vec::new();
        };
        if ws.readonly && self.repo.git_common_dir.starts_with(&ws.workdir) {
            return Vec::new();
        }
        vec![ExtraMount {
            source: self.repo.git_common_dir.clone(),
            target: self.repo.git_common_dir.clone(),
            readonly: ws.readonly,
        }]
    }
}

impl SwarmGitGuard {
    /// Creates an empty dynamic git guard for a coordinator-managed swarm; per-agent worktrees
    /// and branches are created on demand via [`SwarmGitGuard::add_workspace`].
    pub fn new_dynamic(repo: GitRepoInfo, target_branch: Option<String>) -> Self {
        let plan = SwarmGitPlan::build_dynamic(repo, target_branch);
        Self {
            plan,
            readonly_worktree: None,
            created_worktrees: Vec::new(),
            cleaned_up: false,
        }
    }

    /// Creates a dynamic git guard like [`SwarmGitGuard::new_dynamic`], additionally checking out
    /// a clean detached read-only worktree at `repo.base_head` whenever the host `repo_root` is
    /// on a different commit or has uncommitted changes so the coordinator and read-only workers
    /// always observe the exact tree of `repo.base_head`.
    pub fn create_dynamic(repo: GitRepoInfo, target_branch: Option<String>) -> Result<Self> {
        let mut plan = SwarmGitPlan::build_dynamic(repo, target_branch);
        let host_head = run_git_stdout(&plan.repo.repo_root, &["rev-parse", "--verify", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let host_dirty = run_git_stdout(&plan.repo.repo_root, &["status", "--porcelain", "--", "."])
            .map(|s| !s.trim().is_empty())
            .unwrap_or(true);

        let needs_detached_ro = host_head.as_deref() != Some(plan.repo.base_head.as_str()) || host_dirty;
        let readonly_worktree = if needs_detached_ro {
            let ro_seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
            let ro_parent = std::env::temp_dir().join(format!(
                "ai-swarm-ro-{}-{}-{ro_seq}",
                std::process::id(),
                plan.run_id
            ));
            fs::create_dir_all(&ro_parent).with_context(|| {
                format!(
                    "failed to create swarm read-only worktree directory '{}'",
                    ro_parent.display()
                )
            })?;
            fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o700)).with_context(
                || {
                    format!(
                        "failed to set permissions on swarm read-only worktree directory '{}'",
                        ro_parent.display()
                    )
                },
            )?;
            let ro_dir = ro_parent.join("worktree");
            let out = Command::new("git")
                .arg("-C")
                .arg(&plan.repo.repo_root)
                .args([
                    "worktree",
                    "add",
                    "--detach",
                    &ro_dir.to_string_lossy(),
                    &plan.repo.base_head,
                ])
                .output()
                .with_context(|| {
                    format!(
                        "failed to run 'git worktree add --detach' for read-only snapshot at '{}'",
                        ro_dir.display()
                    )
                })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let _ = fs::remove_dir_all(&ro_parent);
                bail!(
                    "failed to create read-only snapshot worktree at '{}': {}",
                    ro_dir.display(),
                    stderr.trim()
                );
            }
            let canonical_ro = fs::canonicalize(&ro_dir).unwrap_or(ro_dir);
            plan.readonly_root = canonical_ro.clone();
            Some(canonical_ro)
        } else {
            None
        };

        Ok(Self {
            plan,
            readonly_worktree,
            created_worktrees: Vec::new(),
            cleaned_up: false,
        })
    }

    /// Dynamically allocates and creates a workspace (and isolated git worktree/branch if
    /// writable) for `agent_name`.
    pub fn add_workspace(
        &mut self,
        agent_name: &str,
        readonly: bool,
    ) -> Result<SwarmAgentGitWorkspace> {
        if self.plan.workspace_for(agent_name).is_some() {
            bail!("git workspace for agent '{}' already exists", agent_name);
        }

        if readonly {
            let ws = SwarmAgentGitWorkspace {
                agent_name: agent_name.to_string(),
                workdir: self.plan.readonly_root.clone(),
                branch: None,
                readonly: true,
            };
            self.plan.workspaces.push(ws.clone());
            return Ok(ws);
        }

        if !self.plan.worktrees_root.exists() {
            fs::create_dir_all(&self.plan.worktrees_root).with_context(|| {
                format!(
                    "failed to create swarm worktrees directory '{}'",
                    self.plan.worktrees_root.display()
                )
            })?;
            fs::set_permissions(&self.plan.worktrees_root, fs::Permissions::from_mode(0o700))
                .with_context(|| {
                    format!(
                        "failed to set permissions on swarm worktrees directory '{}'",
                        self.plan.worktrees_root.display()
                    )
                })?;
        }

        let workdir = self.plan.worktrees_root.join(agent_name);
        let branch = format!("swarm/{}/{}", self.plan.run_id, agent_name);
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.plan.repo.repo_root)
            .args([
                "worktree",
                "add",
                "-b",
                &branch,
                &workdir.to_string_lossy(),
                &self.plan.repo.base_head,
            ])
            .output()
            .with_context(|| {
                format!(
                    "failed to run 'git worktree add' for branch '{branch}' at '{}'",
                    workdir.display()
                )
            })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "failed to create git worktree for branch '{}' at '{}': {}",
                branch,
                workdir.display(),
                stderr.trim()
            );
        }

        let ws = SwarmAgentGitWorkspace {
            agent_name: agent_name.to_string(),
            workdir: workdir.clone(),
            branch: Some(branch.clone()),
            readonly: false,
        };
        self.plan.workspaces.push(ws.clone());
        self.created_worktrees.push((workdir, branch));
        Ok(ws)
    }

    /// Creates real per-agent git worktrees and branches for all writable instances in `instances`.
    pub fn create(repo: GitRepoInfo, instances: &[ResolvedAgentInstance]) -> Result<Self> {
        Self::create_with_target(repo, instances, None)
    }

    /// Creates real per-agent git worktrees and branches for all writable instances in `instances`,
    /// recording an optional target merge branch in the plan.
    pub fn create_with_target(
        repo: GitRepoInfo,
        instances: &[ResolvedAgentInstance],
        target_branch: Option<String>,
    ) -> Result<Self> {
        let plan = SwarmGitPlan::build(repo, instances).with_target_branch(target_branch);
        let has_writable = plan.workspaces.iter().any(|w| !w.readonly);
        if has_writable {
            fs::create_dir_all(&plan.worktrees_root).with_context(|| {
                format!(
                    "failed to create swarm worktrees directory '{}'",
                    plan.worktrees_root.display()
                )
            })?;
            fs::set_permissions(&plan.worktrees_root, fs::Permissions::from_mode(0o700))
                .with_context(|| {
                    format!(
                        "failed to set permissions on swarm worktrees directory '{}'",
                        plan.worktrees_root.display()
                    )
                })?;
        }

        let mut guard = Self {
            plan,
            readonly_worktree: None,
            created_worktrees: Vec::new(),
            cleaned_up: false,
        };

        let to_create: Vec<(PathBuf, String)> = guard
            .plan
            .workspaces
            .iter()
            .filter_map(|w| w.branch.as_ref().map(|b| (w.workdir.clone(), b.clone())))
            .collect();

        for (workdir, branch) in to_create {
            let out = Command::new("git")
                .arg("-C")
                .arg(&guard.plan.repo.repo_root)
                .args([
                    "worktree",
                    "add",
                    "-b",
                    &branch,
                    &workdir.to_string_lossy(),
                    &guard.plan.repo.base_head,
                ])
                .output()
                .with_context(|| {
                    format!(
                        "failed to run 'git worktree add' for branch '{branch}' at '{}'",
                        workdir.display()
                    )
                })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                bail!(
                    "failed to create git worktree for branch '{}' at '{}': {}",
                    branch,
                    workdir.display(),
                    stderr.trim()
                );
            }
            guard.created_worktrees.push((workdir, branch));
        }

        Ok(guard)
    }

    /// Returns the underlying `SwarmGitPlan`.
    pub fn plan(&self) -> &SwarmGitPlan {
        &self.plan
    }

    /// Auto-commits any remaining uncommitted edits in writable worktrees onto their branches,
    /// collects branch summaries, removes temporary worktrees, and deletes empty branches.
    pub fn finalize(
        self,
        fallback_commit_messages: &[(&str, Option<&str>)],
    ) -> Vec<SwarmBranchOutcome> {
        self.finalize_with_skip_auto_commit(fallback_commit_messages, &BTreeSet::new())
    }

    /// Finalizes all worktrees and branches like [`SwarmGitGuard::finalize`], skipping automatic
    /// WIP commits for any agent name present in `skip_auto_commit` (for example, agents that were
    /// explicitly stopped by the coordinator).
    pub fn finalize_with_skip_auto_commit(
        mut self,
        fallback_commit_messages: &[(&str, Option<&str>)],
        skip_auto_commit: &BTreeSet<String>,
    ) -> Vec<SwarmBranchOutcome> {
        let mut outcomes = Vec::new();
        let repo_root = self.plan.repo.repo_root.clone();
        let base_head = self.plan.repo.base_head.clone();

        for ws in &self.plan.workspaces {
            let Some(branch) = &ws.branch else {
                continue;
            };

            let fallback_msg = fallback_commit_messages
                .iter()
                .find(|(name, _)| *name == ws.agent_name)
                .and_then(|(_, msg)| *msg);

            let mut auto_committed_worktree = false;
            if ws.workdir.exists() && !skip_auto_commit.contains(&ws.agent_name) {
                let dirty = run_git_stdout(&ws.workdir, &["status", "--porcelain", "--", "."])
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if dirty {
                    let msg = fallback_msg
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("WIP: uncommitted changes from {}", ws.agent_name)
                        });
                    if auto_commit_worktree(&ws.workdir, &ws.agent_name, &msg).is_ok() {
                        auto_committed_worktree = true;
                    }
                }
            }

            let range = format!("{base_head}..{branch}");
            let commit_count: usize = run_git_stdout(&repo_root, &["rev-list", "--count", &range])
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let commits_oneline = if commit_count > 0 {
                run_git_stdout(&repo_root, &["log", "--oneline", &range])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string()
            } else {
                String::new()
            };
            let diff_stat = if commit_count > 0 {
                run_git_stdout(&repo_root, &["diff", "--stat", &range])
                    .unwrap_or_default()
                    .trim_end()
                    .to_string()
            } else {
                String::new()
            };

            remove_worktree(&repo_root, &ws.workdir);

            let kept = commit_count > 0;
            if !kept {
                delete_branch(&repo_root, branch);
            }

            outcomes.push(SwarmBranchOutcome {
                agent_name: ws.agent_name.clone(),
                branch: branch.clone(),
                kept,
                commit_count,
                commits_oneline,
                diff_stat,
                auto_committed_worktree,
            });
        }

        if let Some(ref ro_wt) = self.readonly_worktree {
            remove_worktree(&repo_root, ro_wt);
            if let Some(parent) = ro_wt.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
        let _ = fs::remove_dir_all(&self.plan.worktrees_root);
        prune_worktrees(&repo_root);
        self.cleaned_up = true;
        outcomes
    }
}

impl Drop for SwarmGitGuard {
    fn drop(&mut self) {
        if self.cleaned_up {
            return;
        }
        let repo_root = &self.plan.repo.repo_root;
        let base_head = &self.plan.repo.base_head;
        for (workdir, branch) in &self.created_worktrees {
            remove_worktree(repo_root, workdir);
            let range = format!("{base_head}..{branch}");
            let commit_count: usize = run_git_stdout(repo_root, &["rev-list", "--count", &range])
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            if commit_count == 0 {
                delete_branch(repo_root, branch);
            }
        }
        if let Some(ref ro_wt) = self.readonly_worktree {
            remove_worktree(repo_root, ro_wt);
            if let Some(parent) = ro_wt.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
        let _ = fs::remove_dir_all(&self.plan.worktrees_root);
        prune_worktrees(repo_root);
        self.cleaned_up = true;
    }
}

fn auto_commit_worktree(workdir: &Path, agent_name: &str, message: &str) -> Result<()> {
    let add_out = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["add", "-A", "--", "."])
        .output()
        .context("failed to run 'git add' in swarm worktree")?;
    if !add_out.status.success() {
        bail!(
            "git add failed in swarm worktree '{}'",
            workdir.display()
        );
    }
    let email = format!("{agent_name}@swarm.local");
    let commit_out = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["-c", "commit.gpgsign=false", "commit", "-m", message])
        .env("GIT_AUTHOR_NAME", agent_name)
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_COMMITTER_NAME", agent_name)
        .env("GIT_COMMITTER_EMAIL", &email)
        .output()
        .context("failed to run 'git commit' in swarm worktree")?;
    if !commit_out.status.success() {
        bail!(
            "git commit failed in swarm worktree '{}'",
            workdir.display()
        );
    }
    Ok(())
}

fn remove_worktree(repo_root: &Path, workdir: &Path) {
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "remove", "--force", &workdir.to_string_lossy()])
        .output();
    if workdir.exists() {
        let _ = fs::remove_dir_all(workdir);
    }
}

fn delete_branch(repo_root: &Path, branch: &str) {
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["branch", "-D", branch])
        .output();
}

fn prune_worktrees(repo_root: &Path) {
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output();
}

/// How a single agent branch was integrated into the swarm target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchMergeMethod {
    /// Target branch fast-forwarded directly to the agent branch.
    FastForward,
    /// Agent branch was already contained in the target branch.
    AlreadyUpToDate,
    /// Clean 3-way git merge with no conflicts.
    GitMerge,
    /// Merge conflict occurred and was resolved by the isolated merge agent.
    AgentResolved {
        conflicted_files: Vec<String>,
        iterations_run: usize,
        summary: String,
    },
}

/// Outcome of merging one agent's branch into the target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedBranchRecord {
    pub agent_name: String,
    pub branch: String,
    pub commit_count: usize,
    pub method: BranchMergeMethod,
}

/// Context passed to the conflict-resolution callback (isolated merge agent) when
/// `git merge` reports conflicts in the temporary merge worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflictContext {
    /// Temporary merge worktree path (detached at the current target branch tip, mid-merge).
    pub workdir: PathBuf,
    /// Shared `.git` common directory to bind-mount read-write into the merge container.
    pub git_common_dir: PathBuf,
    /// Target branch name being constructed/updated.
    pub target_branch: String,
    /// Agent name whose branch is being merged.
    pub agent_name: String,
    /// Agent's swarm branch name being merged into `HEAD`.
    pub source_branch: String,
    /// Commit SHA of `HEAD` right before `git merge <source_branch>` started.
    pub pre_merge_head: String,
    /// List of currently unmerged/conflicted paths (`git diff --name-only --diff-filter=U`).
    pub conflicted_files: Vec<String>,
    /// Oneline commit summary of `source_branch`.
    pub source_commits_oneline: String,
    /// Already-merged `(agent_name, branch_name)` pairs in this run.
    pub already_merged: Vec<(String, String)>,
}

/// Result returned by a conflict-resolution callback after resolving conflicts and committing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResolutionResult {
    pub iterations_run: usize,
    pub summary: String,
}

/// Final summary of merging completed swarm branches into a configured target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmMergeOutcome {
    pub target_branch: String,
    /// `true` if `target_branch` was newly created; `false` if an existing branch was updated.
    pub branch_created: bool,
    /// Previous commit SHA of `target_branch` (or `repo.base_head` if newly created).
    pub previous_head: String,
    pub previous_head_short: String,
    /// Final commit SHA of `target_branch` after all merges.
    pub final_head: String,
    pub final_head_short: String,
    /// Per-branch merge outcomes in merge order.
    pub merged_branches: Vec<MergedBranchRecord>,
    /// Temporary `swarm/*` branches deleted after the target branch was updated.
    pub deleted_swarm_branches: Vec<String>,
}

struct TempMergeWorktreeGuard {
    repo_root: PathBuf,
    merge_root: PathBuf,
    workdir: PathBuf,
}

impl TempMergeWorktreeGuard {
    fn create_detached(
        repo_root: &Path,
        merge_root: PathBuf,
        workdir: PathBuf,
        start_commit: &str,
    ) -> Result<Self> {
        fs::create_dir_all(&merge_root).with_context(|| {
            format!(
                "failed to create swarm merge worktree directory '{}'",
                merge_root.display()
            )
        })?;
        fs::set_permissions(&merge_root, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to set permissions on swarm merge worktree directory '{}'",
                merge_root.display()
            )
        })?;

        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args([
                "worktree",
                "add",
                "--detach",
                &workdir.to_string_lossy(),
                start_commit,
            ])
            .output()
            .with_context(|| {
                format!(
                    "failed to run 'git worktree add --detach' at '{}'",
                    workdir.display()
                )
            })?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&merge_root);
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "failed to create temporary merge worktree at '{}': {}",
                workdir.display(),
                stderr.trim()
            );
        }

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            merge_root,
            workdir,
        })
    }
}

impl Drop for TempMergeWorktreeGuard {
    fn drop(&mut self) {
        remove_worktree(&self.repo_root, &self.workdir);
        let _ = fs::remove_dir_all(&self.merge_root);
        prune_worktrees(&self.repo_root);
    }
}

/// Merges all `kept_branches` into `target_branch` (creating `target_branch` from `repo.base_head`
/// if it does not yet exist).
///
/// Merges happen inside an isolated temporary worktree so the host repository working tree is never
/// left half-merged on failure. For each branch, host `git merge` is attempted first; if a merge
/// conflict occurs, `resolve_conflict` is invoked to resolve and commit the merge.
///
/// Once every branch is cleanly merged, `target_branch` is updated atomically (or fast-forwarded in
/// place if currently checked out in a clean worktree), the temporary merge worktree is removed,
/// and the merged per-agent `swarm/*` branches are deleted.
pub fn merge_swarm_branches<F>(
    repo: &GitRepoInfo,
    target_branch: &str,
    kept_branches: &[SwarmBranchOutcome],
    mut resolve_conflict: F,
) -> Result<SwarmMergeOutcome>
where
    F: FnMut(&MergeConflictContext) -> Result<MergeResolutionResult>,
{
    validate_branch_name(target_branch)?;
    if kept_branches.is_empty() {
        bail!("no agent branches with commits to merge into '{target_branch}'");
    }

    let existed = branch_exists(&repo.repo_root, target_branch);
    let checked_out_wt = if existed {
        find_worktree_for_branch(&repo.repo_root, target_branch)
    } else {
        None
    };

    if let Some(ref wt_path) = checked_out_wt {
        let dirty_tracked = run_git_stdout(
            wt_path,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
        if dirty_tracked {
            bail!(
                "cannot merge into branch '{}' because it is currently checked out with uncommitted changes in '{}'; commit or stash those changes, or switch branches (agent branches have been kept)",
                target_branch,
                wt_path.display()
            );
        }
    }

    let start_commit = if existed {
        run_git_stdout(
            &repo.repo_root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{target_branch}^{{commit}}"),
            ],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .with_context(|| format!("failed to resolve existing target branch '{target_branch}'"))?
    } else {
        repo.base_head.clone()
    };
    let start_commit_short =
        run_git_stdout(&repo.repo_root, &["rev-parse", "--short", &start_commit])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| start_commit.chars().take(7).collect());

    let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = format_utc_run_stamp();
    let merge_root = std::env::temp_dir().join(format!(
        "ai-swarm-merge-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let merge_workdir = merge_root.join("worktree");
    let wt_guard = TempMergeWorktreeGuard::create_detached(
        &repo.repo_root,
        merge_root,
        merge_workdir.clone(),
        &start_commit,
    )?;

    let mut merged_branches = Vec::with_capacity(kept_branches.len());
    let mut already_merged: Vec<(String, String)> = Vec::new();

    for b in kept_branches {
        let pre_merge_head = run_git_stdout(&merge_workdir, &["rev-parse", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .context("failed to read HEAD in temporary merge worktree")?;

        if is_git_ancestor(&merge_workdir, &b.branch, "HEAD") {
            merged_branches.push(MergedBranchRecord {
                agent_name: b.agent_name.clone(),
                branch: b.branch.clone(),
                commit_count: b.commit_count,
                method: BranchMergeMethod::AlreadyUpToDate,
            });
            already_merged.push((b.agent_name.clone(), b.branch.clone()));
            continue;
        }

        let will_ff = is_git_ancestor(&merge_workdir, "HEAD", &b.branch);
        let merge_msg = format!("Merge swarm branch '{}' into {}", b.branch, target_branch);
        let merge_out = Command::new("git")
            .arg("-C")
            .arg(&merge_workdir)
            .args([
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-edit",
                "-m",
                &merge_msg,
                &b.branch,
            ])
            .env("GIT_AUTHOR_NAME", "ai-swarm")
            .env("GIT_AUTHOR_EMAIL", "swarm@swarm.local")
            .env("GIT_COMMITTER_NAME", "ai-swarm")
            .env("GIT_COMMITTER_EMAIL", "swarm@swarm.local")
            .output()
            .with_context(|| {
                format!(
                    "failed to run 'git merge' for branch '{}' into '{}'",
                    b.branch, target_branch
                )
            })?;

        if merge_out.status.success() {
            let method = if will_ff {
                BranchMergeMethod::FastForward
            } else {
                BranchMergeMethod::GitMerge
            };
            merged_branches.push(MergedBranchRecord {
                agent_name: b.agent_name.clone(),
                branch: b.branch.clone(),
                commit_count: b.commit_count,
                method,
            });
            already_merged.push((b.agent_name.clone(), b.branch.clone()));
            continue;
        }

        let conflicts = conflicted_files(&merge_workdir);
        let in_progress = is_merge_in_progress(&merge_workdir);
        if conflicts.is_empty() && !in_progress {
            let stderr = String::from_utf8_lossy(&merge_out.stderr);
            let stdout = String::from_utf8_lossy(&merge_out.stdout);
            let detail = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            bail!(
                "git merge of '{}' into '{}' failed: {}",
                b.branch,
                target_branch,
                detail
            );
        }

        let conflict_ctx = MergeConflictContext {
            workdir: merge_workdir.clone(),
            git_common_dir: repo.git_common_dir.clone(),
            target_branch: target_branch.to_string(),
            agent_name: b.agent_name.clone(),
            source_branch: b.branch.clone(),
            pre_merge_head: pre_merge_head.clone(),
            conflicted_files: conflicts.clone(),
            source_commits_oneline: b.commits_oneline.clone(),
            already_merged: already_merged.clone(),
        };

        let res = resolve_conflict(&conflict_ctx).with_context(|| {
            format!(
                "failed to resolve merge conflicts for '{}' into '{}'",
                b.branch, target_branch
            )
        })?;

        let remaining_conflicts = conflicted_files(&merge_workdir);
        if !remaining_conflicts.is_empty() {
            bail!(
                "merge conflict resolution for '{}' left unresolved files: {}",
                b.branch,
                remaining_conflicts.join(", ")
            );
        }
        if is_merge_in_progress(&merge_workdir) {
            bail!(
                "merge conflict resolution for '{}' did not complete the merge commit (MERGE_HEAD still present)",
                b.branch
            );
        }
        let dirty = run_git_stdout(&merge_workdir, &["status", "--porcelain", "--", "."])
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if dirty {
            bail!(
                "merge conflict resolution for '{}' left uncommitted changes in the merge worktree",
                b.branch
            );
        }
        if !is_git_ancestor(&merge_workdir, &b.branch, "HEAD") {
            bail!(
                "merge conflict resolution finished, but '{}' is not merged into HEAD",
                b.branch
            );
        }
        if !is_git_ancestor(&merge_workdir, &pre_merge_head, "HEAD") {
            bail!(
                "merge conflict resolution finished, but previous target branch history ({}) is no longer an ancestor of HEAD",
                pre_merge_head
            );
        }

        merged_branches.push(MergedBranchRecord {
            agent_name: b.agent_name.clone(),
            branch: b.branch.clone(),
            commit_count: b.commit_count,
            method: BranchMergeMethod::AgentResolved {
                conflicted_files: conflicts,
                iterations_run: res.iterations_run,
                summary: res.summary,
            },
        });
        already_merged.push((b.agent_name.clone(), b.branch.clone()));
    }

    let final_head = run_git_stdout(&merge_workdir, &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context("failed to read final HEAD in temporary merge worktree")?;
    let final_head_short = run_git_stdout(&repo.repo_root, &["rev-parse", "--short", &final_head])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| final_head.chars().take(7).collect());

    if let Some(ref wt_path) = checked_out_wt {
        let ff_out = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["merge", "--ff-only", &final_head])
            .output()
            .with_context(|| {
                format!(
                    "failed to fast-forward checked-out branch '{}' in '{}'",
                    target_branch,
                    wt_path.display()
                )
            })?;
        if !ff_out.status.success() {
            let stderr = String::from_utf8_lossy(&ff_out.stderr);
            bail!(
                "failed to fast-forward checked-out branch '{}' in '{}': {} (agent branches have been kept)",
                target_branch,
                wt_path.display(),
                stderr.trim()
            );
        }
    } else {
        let full_ref = format!("refs/heads/{target_branch}");
        let old_oid = if existed { start_commit.as_str() } else { "" };
        let upd = Command::new("git")
            .arg("-C")
            .arg(&repo.repo_root)
            .args(["update-ref", &full_ref, &final_head, old_oid])
            .output()
            .with_context(|| format!("failed to update git ref '{full_ref}'"))?;
        if !upd.status.success() {
            let stderr = String::from_utf8_lossy(&upd.stderr);
            bail!(
                "failed to update target branch '{}': {} (agent branches have been kept)",
                target_branch,
                stderr.trim()
            );
        }
    }

    drop(wt_guard);

    let mut deleted_swarm_branches = Vec::new();
    for b in kept_branches {
        if b.branch != target_branch {
            delete_branch(&repo.repo_root, &b.branch);
            deleted_swarm_branches.push(b.branch.clone());
        }
    }

    Ok(SwarmMergeOutcome {
        target_branch: target_branch.to_string(),
        branch_created: !existed,
        previous_head: start_commit,
        previous_head_short: start_commit_short,
        final_head,
        final_head_short,
        merged_branches,
        deleted_swarm_branches,
    })
}

/// Outcome of committing `project.yaml` to `.swarm/project.yaml` on a swarm target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmProjectCommitOutcome {
    pub branch: String,
    /// `true` if `branch` did not exist before this call and was created from `repo.base_head`.
    pub branch_created: bool,
    /// `true` if a new git commit was created; `false` if `.swarm/project.yaml` was already identical.
    pub committed: bool,
    /// Resulting commit SHA of `branch` (to be used as the base commit for swarm worktrees).
    pub commit_sha: String,
    pub commit_short: String,
    /// Previous commit SHA of `branch` (or `repo.base_head` if `branch` was newly created).
    pub previous_head: String,
    pub previous_head_short: String,
}

/// Copies `raw_project_yaml` verbatim to `.swarm/project.yaml` and commits it onto `target_branch`
/// inside an isolated temporary worktree.
///
/// - If `target_branch` does not exist yet, it is created from `repo.base_head`.
/// - If `target_branch` already exists, the commit is placed on top of `target_branch`'s current tip.
/// - If `target_branch` is currently checked out in a worktree, that worktree must have no
///   uncommitted tracked changes (and no untracked `.swarm/project.yaml`), and is fast-forwarded
///   cleanly once the commit succeeds.
pub fn commit_swarm_project_yaml(
    repo: &GitRepoInfo,
    target_branch: &str,
    raw_project_yaml: &str,
    commit_message: Option<&str>,
) -> Result<SwarmProjectCommitOutcome> {
    validate_branch_name(target_branch)?;

    let existed = branch_exists(&repo.repo_root, target_branch);
    let checked_out_wt = if existed {
        find_worktree_for_branch(&repo.repo_root, target_branch)
    } else {
        None
    };

    if let Some(ref wt_path) = checked_out_wt {
        let dirty_tracked = run_git_stdout(
            wt_path,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
        if dirty_tracked {
            bail!(
                "cannot commit '{}' onto branch '{}' because it is currently checked out with uncommitted changes in '{}'; commit or stash those changes, or switch branches",
                SWARM_PROJECT_REL_PATH,
                target_branch,
                wt_path.display()
            );
        }
        let dirty_project_file = run_git_stdout(
            wt_path,
            &["status", "--porcelain", "--", SWARM_PROJECT_REL_PATH],
        )
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
        if dirty_project_file {
            bail!(
                "cannot commit '{}' onto branch '{}' because '{}' has uncommitted or untracked changes in '{}'",
                SWARM_PROJECT_REL_PATH,
                target_branch,
                SWARM_PROJECT_REL_PATH,
                wt_path.display()
            );
        }
    }

    let start_commit = if existed {
        run_git_stdout(
            &repo.repo_root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{target_branch}^{{commit}}"),
            ],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .with_context(|| format!("failed to resolve existing target branch '{target_branch}'"))?
    } else {
        repo.base_head.clone()
    };
    let start_commit_short =
        run_git_stdout(&repo.repo_root, &["rev-parse", "--short", &start_commit])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| start_commit.chars().take(7).collect());

    let seq = SWARM_GIT_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = format_utc_run_stamp();
    let wt_root = std::env::temp_dir().join(format!(
        "ai-swarm-project-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let wt_workdir = wt_root.join("worktree");
    let wt_guard = TempMergeWorktreeGuard::create_detached(
        &repo.repo_root,
        wt_root,
        wt_workdir.clone(),
        &start_commit,
    )?;

    let dest_path = wt_workdir.join(SWARM_PROJECT_REL_PATH);
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create directory '{}' for swarm project file",
                parent.display()
            )
        })?;
    }
    fs::write(&dest_path, raw_project_yaml.as_bytes()).with_context(|| {
        format!(
            "failed to write '{}' in temporary worktree",
            dest_path.display()
        )
    })?;

    let add_out = Command::new("git")
        .arg("-C")
        .arg(&wt_workdir)
        .args(["add", "-f", "--", SWARM_PROJECT_REL_PATH])
        .output()
        .context("failed to run 'git add' for .swarm/project.yaml")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        bail!(
            "failed to stage '{}': {}",
            SWARM_PROJECT_REL_PATH,
            stderr.trim()
        );
    }

    let diff_status = Command::new("git")
        .arg("-C")
        .arg(&wt_workdir)
        .args(["diff", "--cached", "--quiet", "--", SWARM_PROJECT_REL_PATH])
        .status()
        .context("failed to check staged changes for .swarm/project.yaml")?;

    let (commit_sha, commit_short, committed) = if diff_status.success() {
        if !existed {
            let full_ref = format!("refs/heads/{target_branch}");
            let upd = Command::new("git")
                .arg("-C")
                .arg(&repo.repo_root)
                .args(["update-ref", &full_ref, &start_commit, ""])
                .output()
                .with_context(|| format!("failed to create git branch '{target_branch}'"))?;
            if !upd.status.success() {
                let stderr = String::from_utf8_lossy(&upd.stderr);
                bail!(
                    "failed to create target branch '{}': {}",
                    target_branch,
                    stderr.trim()
                );
            }
        }
        (start_commit.clone(), start_commit_short.clone(), false)
    } else {
        let default_msg = format!("swarm: record {SWARM_PROJECT_REL_PATH} for {target_branch}");
        let msg = commit_message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_msg);
        let commit_out = Command::new("git")
            .arg("-C")
            .arg(&wt_workdir)
            .args(["-c", "commit.gpgsign=false", "commit", "-m", msg])
            .env("GIT_AUTHOR_NAME", "ai-swarm")
            .env("GIT_AUTHOR_EMAIL", "swarm@swarm.local")
            .env("GIT_COMMITTER_NAME", "ai-swarm")
            .env("GIT_COMMITTER_EMAIL", "swarm@swarm.local")
            .output()
            .context("failed to commit .swarm/project.yaml")?;
        if !commit_out.status.success() {
            let stderr = String::from_utf8_lossy(&commit_out.stderr);
            let stdout = String::from_utf8_lossy(&commit_out.stdout);
            let detail = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            bail!("failed to commit '{}': {}", SWARM_PROJECT_REL_PATH, detail);
        }

        let new_head = run_git_stdout(&wt_workdir, &["rev-parse", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .context("failed to read new HEAD after committing .swarm/project.yaml")?;
        let new_head_short =
            run_git_stdout(&repo.repo_root, &["rev-parse", "--short", &new_head])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| new_head.chars().take(7).collect());

        if let Some(ref wt_path) = checked_out_wt {
            let ff_out = Command::new("git")
                .arg("-C")
                .arg(wt_path)
                .args(["merge", "--ff-only", &new_head])
                .output()
                .with_context(|| {
                    format!(
                        "failed to fast-forward checked-out branch '{}' in '{}'",
                        target_branch,
                        wt_path.display()
                    )
                })?;
            if !ff_out.status.success() {
                let stderr = String::from_utf8_lossy(&ff_out.stderr);
                bail!(
                    "failed to fast-forward checked-out branch '{}' in '{}': {}",
                    target_branch,
                    wt_path.display(),
                    stderr.trim()
                );
            }
        } else {
            let full_ref = format!("refs/heads/{target_branch}");
            let old_oid = if existed { start_commit.as_str() } else { "" };
            let upd = Command::new("git")
                .arg("-C")
                .arg(&repo.repo_root)
                .args(["update-ref", &full_ref, &new_head, old_oid])
                .output()
                .with_context(|| format!("failed to update git ref '{full_ref}'"))?;
            if !upd.status.success() {
                let stderr = String::from_utf8_lossy(&upd.stderr);
                bail!(
                    "failed to update target branch '{}': {}",
                    target_branch,
                    stderr.trim()
                );
            }
        }

        (new_head, new_head_short, true)
    };

    drop(wt_guard);

    Ok(SwarmProjectCommitOutcome {
        branch: target_branch.to_string(),
        branch_created: !existed,
        committed,
        commit_sha,
        commit_short,
        previous_head: start_commit,
        previous_head_short: start_commit_short,
    })
}

/// A single historical `.swarm/project.yaml` commit read from git history for `ai reswarm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmProjectHistoryEntry {
    pub commit_sha: String,
    pub commit_short: String,
    pub subject: String,
    pub yaml_content: String,
}

/// Chronological history of `.swarm/project.yaml` on a git ref, ready to replay via `ai reswarm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmProjectHistory {
    pub source_ref: String,
    pub source_head: String,
    /// First parent of the earliest `.swarm/project.yaml` commit, if not a root commit.
    pub default_base_commit: Option<String>,
    pub default_base_commit_short: Option<String>,
    /// Chronological list (oldest to newest) of historical `.swarm/project.yaml` snapshots.
    pub entries: Vec<SwarmProjectHistoryEntry>,
}

/// Resolves a git ref to its full commit SHA and short SHA.
pub fn resolve_git_commit(repo_root: &Path, git_ref: &str) -> Result<(String, String)> {
    let trimmed = git_ref.trim();
    if trimmed.is_empty() {
        bail!("git ref cannot be empty");
    }
    let verify_arg = format!("{trimmed}^{{commit}}");
    let full = run_git_stdout(repo_root, &["rev-parse", "--verify", &verify_arg])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .with_context(|| {
            format!(
                "git ref '{}' does not resolve to a commit in '{}'",
                trimmed,
                repo_root.display()
            )
        })?;
    let short = run_git_stdout(repo_root, &["rev-parse", "--short", &full])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| full.chars().take(7).collect());
    Ok((full, short))
}

/// Reads the chronological history of `.swarm/project.yaml` reachable from `source_ref`.
///
/// Works cleanly across merge commits, squash merges, and rebase merges, skipping commits
/// that deleted `.swarm/project.yaml`.
pub fn collect_swarm_project_history(
    repo_root: &Path,
    source_ref: &str,
) -> Result<SwarmProjectHistory> {
    let (source_head, _) = resolve_git_commit(repo_root, source_ref)?;

    let log_out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "log",
            "--topo-order",
            "--reverse",
            "--format=%H%x1f%h%x1f%s",
            &source_head,
            "--",
            SWARM_PROJECT_REL_PATH,
        ])
        .output()
        .with_context(|| {
            format!(
                "failed to inspect git history of '{}' in '{}'",
                SWARM_PROJECT_REL_PATH,
                repo_root.display()
            )
        })?;
    if !log_out.status.success() {
        let stderr = String::from_utf8_lossy(&log_out.stderr);
        bail!(
            "failed to read git history of '{}' at '{}': {}",
            SWARM_PROJECT_REL_PATH,
            source_ref,
            stderr.trim()
        );
    }

    let raw_log = String::from_utf8_lossy(&log_out.stdout);
    let mut entries = Vec::new();
    for line in raw_log.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\x1f');
        let Some(commit_sha) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let commit_short = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| commit_sha.chars().take(7).collect());
        let subject = parts.next().unwrap_or_default().trim().to_string();

        let blob_spec = format!("{commit_sha}:{SWARM_PROJECT_REL_PATH}");
        let show_out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["show", &blob_spec])
            .output()
            .with_context(|| format!("failed to run 'git show {blob_spec}'"))?;
        if !show_out.status.success() {
            // File was deleted in this commit; skip it.
            continue;
        }
        let yaml_content = String::from_utf8(show_out.stdout).with_context(|| {
            format!(
                "'{}' at commit {} is not valid UTF-8",
                SWARM_PROJECT_REL_PATH, commit_short
            )
        })?;

        entries.push(SwarmProjectHistoryEntry {
            commit_sha: commit_sha.to_string(),
            commit_short,
            subject,
            yaml_content,
        });
    }

    if entries.is_empty() {
        bail!(
            "no history found for '{}' reachable from '{}' in '{}'",
            SWARM_PROJECT_REL_PATH,
            source_ref,
            repo_root.display()
        );
    }

    let first_parent_spec = format!("{}^1", entries[0].commit_sha);
    let default_base_commit =
        run_git_stdout(repo_root, &["rev-parse", "--verify", &first_parent_spec])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    let default_base_commit_short = default_base_commit.as_deref().map(|sha| {
        run_git_stdout(repo_root, &["rev-parse", "--short", sha])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sha.chars().take(7).collect())
    });

    Ok(SwarmProjectHistory {
        source_ref: source_ref.to_string(),
        source_head,
        default_base_commit,
        default_base_commit_short,
        entries,
    })
}

/// Creates a brand-new `target_branch` in `repo_root` for `ai reswarm` without modifying the
/// current working tree or `HEAD`.
///
/// - Fails if `target_branch` already exists.
/// - If `base_commit` is `Some(sha)`, points `target_branch` at `sha`.
/// - If `base_commit` is `None`, creates an empty orphan initial commit and points `target_branch`
///   at it.
pub fn create_reswarm_branch_in_repo(
    repo_root: &Path,
    target_branch: &str,
    base_commit: Option<&str>,
) -> Result<(String, String)> {
    validate_branch_name(target_branch)?;
    if branch_exists(repo_root, target_branch) {
        bail!(
            "target branch '{}' already exists in '{}'; choose a new branch name for 'ai reswarm'",
            target_branch,
            repo_root.display()
        );
    }

    let start_sha = match base_commit {
        Some(base) => {
            let (full, _) = resolve_git_commit(repo_root, base)?;
            full
        }
        None => {
            let tree_out = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .arg("mktree")
                .stdin(Stdio::null())
                .output()
                .context("failed to run 'git mktree' for empty reswarm base")?;
            if !tree_out.status.success() {
                let stderr = String::from_utf8_lossy(&tree_out.stderr);
                bail!("failed to create empty git tree for reswarm: {}", stderr.trim());
            }
            let empty_tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
            let commit_msg = format!("reswarm: initialize empty base for {target_branch}");
            let commit_out = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "commit-tree",
                    &empty_tree,
                    "-m",
                    &commit_msg,
                ])
                .env("GIT_AUTHOR_NAME", "ai-swarm")
                .env("GIT_AUTHOR_EMAIL", "swarm@swarm.local")
                .env("GIT_COMMITTER_NAME", "ai-swarm")
                .env("GIT_COMMITTER_EMAIL", "swarm@swarm.local")
                .output()
                .context("failed to run 'git commit-tree' for empty reswarm base")?;
            if !commit_out.status.success() {
                let stderr = String::from_utf8_lossy(&commit_out.stderr);
                bail!(
                    "failed to create empty initial commit for reswarm: {}",
                    stderr.trim()
                );
            }
            String::from_utf8_lossy(&commit_out.stdout).trim().to_string()
        }
    };

    let full_ref = format!("refs/heads/{target_branch}");
    let upd = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["update-ref", &full_ref, &start_sha, ""])
        .output()
        .with_context(|| format!("failed to create branch '{target_branch}'"))?;
    if !upd.status.success() {
        let stderr = String::from_utf8_lossy(&upd.stderr);
        bail!(
            "failed to create reswarm branch '{}': {}",
            target_branch,
            stderr.trim()
        );
    }

    let short = run_git_stdout(repo_root, &["rev-parse", "--short", &start_sha])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| start_sha.chars().take(7).collect());
    Ok((start_sha, short))
}

/// Initializes a fresh git repository at `dest_dir` on `target_branch` for `ai reswarm --dest`,
/// optionally seeding its initial commit with the snapshot tree of `base_commit` from
/// `source_repo_root` (with zero prior git history).
pub fn init_reswarm_dest_repo(
    source_repo_root: &Path,
    dest_dir: &Path,
    target_branch: &str,
    base_commit: Option<&str>,
) -> Result<GitRepoInfo> {
    validate_branch_name(target_branch)?;

    if dest_dir.exists() {
        if !dest_dir.is_dir() {
            bail!(
                "destination '{}' already exists and is not a directory",
                dest_dir.display()
            );
        }
        let mut entries = fs::read_dir(dest_dir).with_context(|| {
            format!(
                "failed to inspect destination directory '{}'",
                dest_dir.display()
            )
        })?;
        if entries.next().transpose()?.is_some() {
            bail!(
                "destination directory '{}' already exists and is not empty",
                dest_dir.display()
            );
        }
    } else {
        fs::create_dir_all(dest_dir).with_context(|| {
            format!(
                "failed to create destination directory '{}'",
                dest_dir.display()
            )
        })?;
    }

    let init_out = Command::new("git")
        .arg("-C")
        .arg(dest_dir)
        .arg("init")
        .output()
        .with_context(|| format!("failed to run 'git init' in '{}'", dest_dir.display()))?;
    if !init_out.status.success() {
        let stderr = String::from_utf8_lossy(&init_out.stderr);
        bail!(
            "git init failed in '{}': {}",
            dest_dir.display(),
            stderr.trim()
        );
    }

    let sym_out = Command::new("git")
        .arg("-C")
        .arg(dest_dir)
        .args(["symbolic-ref", "HEAD", &format!("refs/heads/{target_branch}")])
        .output()
        .context("failed to set initial branch in destination repo")?;
    if !sym_out.status.success() {
        let stderr = String::from_utf8_lossy(&sym_out.stderr);
        bail!(
            "failed to set initial branch '{}' in '{}': {}",
            target_branch,
            dest_dir.display(),
            stderr.trim()
        );
    }

    for (key, val) in [("user.name", "ai-swarm"), ("user.email", "swarm@swarm.local")] {
        let cfg = Command::new("git")
            .arg("-C")
            .arg(dest_dir)
            .args(["config", key, val])
            .output()
            .with_context(|| format!("failed to set git config {key} in destination repo"))?;
        if !cfg.status.success() {
            let stderr = String::from_utf8_lossy(&cfg.stderr);
            bail!("git config {key} failed: {}", stderr.trim());
        }
    }

    let init_msg = if let Some(base_sha) = base_commit {
        let (resolved_sha, short_sha) = resolve_git_commit(source_repo_root, base_sha)?;
        let has_files = run_git_stdout(
            source_repo_root,
            &["ls-tree", "-r", "--name-only", &resolved_sha],
        )
        .is_some_and(|s| !s.trim().is_empty());

        if has_files {
            let mut archive_child = Command::new("git")
                .arg("-C")
                .arg(source_repo_root)
                .args(["archive", "--format=tar", &resolved_sha])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed to spawn 'git archive' to seed reswarm destination")?;
            let archive_stdout = archive_child
                .stdout
                .take()
                .context("failed to capture stdout from 'git archive'")?;
            let tar_out = Command::new("tar")
                .arg("-x")
                .arg("-C")
                .arg(dest_dir)
                .stdin(Stdio::from(archive_stdout))
                .output()
                .context("failed to run 'tar' to extract reswarm base snapshot")?;
            let archive_out = archive_child
                .wait_with_output()
                .context("failed waiting for 'git archive'")?;
            if !archive_out.status.success() {
                let stderr = String::from_utf8_lossy(&archive_out.stderr);
                bail!(
                    "git archive failed for base commit {}: {}",
                    short_sha,
                    stderr.trim()
                );
            }
            if !tar_out.status.success() {
                let stderr = String::from_utf8_lossy(&tar_out.stderr);
                bail!(
                    "tar extraction failed in '{}': {}",
                    dest_dir.display(),
                    stderr.trim()
                );
            }
        }
        format!("reswarm: initialize base from {short_sha}")
    } else {
        format!("reswarm: initialize empty base for {target_branch}")
    };

    let add_out = Command::new("git")
        .arg("-C")
        .arg(dest_dir)
        .args(["add", "-A", "--", "."])
        .output()
        .context("failed to run 'git add' in destination repo")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        bail!("git add failed in destination repo: {}", stderr.trim());
    }

    let commit_out = Command::new("git")
        .arg("-C")
        .arg(dest_dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            &init_msg,
        ])
        .env("GIT_AUTHOR_NAME", "ai-swarm")
        .env("GIT_AUTHOR_EMAIL", "swarm@swarm.local")
        .env("GIT_COMMITTER_NAME", "ai-swarm")
        .env("GIT_COMMITTER_EMAIL", "swarm@swarm.local")
        .output()
        .context("failed to create initial commit in destination repo")?;
    if !commit_out.status.success() {
        let stderr = String::from_utf8_lossy(&commit_out.stderr);
        bail!(
            "initial git commit failed in '{}': {}",
            dest_dir.display(),
            stderr.trim()
        );
    }

    ensure_git_repository(dest_dir)
}
