use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
