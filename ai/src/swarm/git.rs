use crate::isolate::runner::ExtraMount;
use crate::project::ResolvedAgentInstance;
use anyhow::{bail, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Filename inside `.git/` where the agent's prepared commit message is saved.
pub const COMMIT_MSG_FILENAME: &str = "AI_AGENT_COMMIT_MSG";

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
    pub workspaces: Vec<SwarmAgentGitWorkspace>,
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

        Self {
            run_id,
            repo,
            worktrees_root,
            workspaces,
        }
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
    /// Creates real per-agent git worktrees and branches for all writable instances in `instances`.
    pub fn create(repo: GitRepoInfo, instances: &[ResolvedAgentInstance]) -> Result<Self> {
        let plan = SwarmGitPlan::build(repo, instances);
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
        mut self,
        fallback_commit_messages: &[(&str, Option<&str>)],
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
            if ws.workdir.exists() {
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
