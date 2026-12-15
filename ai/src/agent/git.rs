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
