use crate::diff::{parse_unified_diff, DiffStats, FileDiff};
use crate::tree::{build_directory_tree, TreeNode};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum bytes read from `git diff` stdout (32 MiB) to avoid OOM on huge diffs.
const MAX_GIT_DIFF_BYTES: usize = 32 * 1024 * 1024;
/// Maximum bytes read from auxiliary git metadata commands (4 MiB).
const MAX_GIT_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes captured from git stderr (256 KiB).
const MAX_GIT_STDERR_BYTES: usize = 256 * 1024;

/// Git's canonical empty tree object hash, used as the diff base for root commits.
pub const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Special target token representing uncommitted working-tree changes against HEAD (or `--base`).
pub const WORKING_TREE_TARGET: &str = "NOW";

/// Classification of how the user-supplied target ref was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Commit,
    Branch,
    Range,
    ExplicitBase,
    WorkingTree,
}

/// Summary information for an individual commit in the diff range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub sha: String,
    pub short_sha: String,
    pub subject: String,
    pub body: String,
    pub author_name: String,
    pub author_email: String,
    pub timestamp: String,
}

/// Resolved target metadata for the diff session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffMetadata {
    pub repo_name: String,
    #[serde(skip_serializing, default)]
    pub repo_root: String,
    pub target_input: String,
    pub target_kind: TargetKind,
    pub base_ref_label: String,
    pub head_ref_label: String,
    pub base_sha: String,
    pub base_short_sha: String,
    #[serde(default)]
    pub base_tags: Vec<String>,
    #[serde(default)]
    pub base_refs: Vec<String>,
    pub head_sha: String,
    pub head_short_sha: String,
    #[serde(default)]
    pub head_tags: Vec<String>,
    #[serde(default)]
    pub head_refs: Vec<String>,
    pub is_root_commit: bool,
    pub head_commit: CommitInfo,
    pub commits: Vec<CommitInfo>,
}

/// Complete loaded diff snapshot from a git repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedDiff {
    pub metadata: DiffMetadata,
    pub stats: DiffStats,
    pub files: Vec<FileDiff>,
    pub tree: Vec<TreeNode>,
    pub raw_diff: String,
}

/// Validate a single git ref token to prevent option injection or malformed input.
pub fn validate_single_ref(ref_str: &str) -> Result<()> {
    let trimmed = ref_str.trim();
    if trimmed.is_empty() {
        bail!("git ref must not be empty");
    }
    if trimmed.starts_with('-') {
        bail!("invalid git ref '{trimmed}': refs must not start with '-'");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid git ref '{trimmed}': refs must not contain whitespace or control characters");
    }
    if trimmed.contains("..") {
        bail!("invalid git ref '{trimmed}': unexpected range operator '..'");
    }
    Ok(())
}

/// Validate a target expression (single ref, `A..B`, or `A...B`).
pub fn validate_target_expr(target: &str) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        bail!("target ref must not be empty");
    }
    if trimmed.starts_with('-') {
        bail!("invalid target '{trimmed}': refs must not start with '-'");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid target '{trimmed}': refs must not contain whitespace or control characters");
    }
    if let Some((left, right)) = trimmed.split_once("...") {
        if !left.is_empty() {
            validate_single_ref(left)?;
        }
        if !right.is_empty() {
            validate_single_ref(right)?;
        }
    } else if let Some((left, right)) = trimmed.split_once("..") {
        if !left.is_empty() {
            validate_single_ref(left)?;
        }
        if !right.is_empty() {
            validate_single_ref(right)?;
        }
    } else {
        validate_single_ref(trimmed)?;
    }
    Ok(())
}

/// Resolve repository root, base/head commits, metadata, and structured unified diff.
pub fn load_diff(repo_path: &Path, target: &str, explicit_base: Option<&str>) -> Result<LoadedDiff> {
    validate_target_expr(target)?;
    if let Some(base) = explicit_base {
        validate_single_ref(base)?;
        if target.contains("..") {
            bail!("cannot combine --base with a range target '{target}'");
        }
    }

    let repo_root = resolve_repo_root(repo_path)?;
    let repo_name = repo_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repository".to_string());

    let resolved = resolve_target_range(&repo_root, target.trim(), explicit_base.map(str::trim))?;

    let (head_commit, commits, base_refs, base_tags, head_refs, head_tags, raw_diff) =
        if resolved.is_working_tree {
            let subject = if resolved.is_root_commit {
                "Uncommitted changes (unborn HEAD)".to_string()
            } else {
                format!("Uncommitted changes against {}", resolved.base_label)
            };
            let head_commit = CommitInfo {
                sha: WORKING_TREE_TARGET.to_string(),
                short_sha: WORKING_TREE_TARGET.to_string(),
                subject,
                body: String::new(),
                author_name: String::new(),
                author_email: String::new(),
                timestamp: String::new(),
            };
            let commits = if resolved.is_root_commit || explicit_base.is_none() {
                Vec::new()
            } else if let Ok(current_head_sha) = rev_parse_commit(&repo_root, "HEAD") {
                read_commit_range(&repo_root, &resolved.base_sha, &current_head_sha)?
            } else {
                Vec::new()
            };
            let (base_refs, base_tags) = if resolved.is_root_commit {
                (Vec::new(), Vec::new())
            } else {
                read_commit_refs_and_tags(&repo_root, &resolved.base_sha)
            };
            let mut raw_diff = run_git_bounded(
                &repo_root,
                &[
                    "-c",
                    "diff.noprefix=false",
                    "-c",
                    "diff.mnemonicPrefix=false",
                    "diff",
                    "--unified=3",
                    "--find-renames",
                    "--find-copies",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--end-of-options",
                    &resolved.base_sha,
                    "--",
                ],
                MAX_GIT_DIFF_BYTES,
            )
            .context("failed to generate git diff for working tree")?;

            append_untracked_files_diff(&repo_root, &mut raw_diff)?;

            (
                head_commit,
                commits,
                base_refs,
                base_tags,
                Vec::new(),
                Vec::new(),
                raw_diff,
            )
        } else {
            let head_commit = read_commit_info(&repo_root, &resolved.head_sha)?;
            let commits = if resolved.is_root_commit {
                vec![head_commit.clone()]
            } else {
                read_commit_range(&repo_root, &resolved.base_sha, &resolved.head_sha)?
            };
            let (base_refs, base_tags) = if resolved.is_root_commit {
                (Vec::new(), Vec::new())
            } else {
                read_commit_refs_and_tags(&repo_root, &resolved.base_sha)
            };
            let (head_refs, head_tags) =
                if !resolved.is_root_commit && resolved.base_sha == resolved.head_sha {
                    (base_refs.clone(), base_tags.clone())
                } else {
                    read_commit_refs_and_tags(&repo_root, &resolved.head_sha)
                };

            let raw_diff = run_git_bounded(
                &repo_root,
                &[
                    "-c",
                    "diff.noprefix=false",
                    "-c",
                    "diff.mnemonicPrefix=false",
                    "diff",
                    "--unified=3",
                    "--find-renames",
                    "--find-copies",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--end-of-options",
                    &resolved.base_sha,
                    &resolved.head_sha,
                    "--",
                ],
                MAX_GIT_DIFF_BYTES,
            )
            .context("failed to generate git diff")?;

            (
                head_commit,
                commits,
                base_refs,
                base_tags,
                head_refs,
                head_tags,
                raw_diff,
            )
        };

    let files = parse_unified_diff(&raw_diff);
    let stats = DiffStats::from_files(&files);
    let tree = build_directory_tree(&files);

    let metadata = DiffMetadata {
        repo_name,
        repo_root: repo_root.to_string_lossy().into_owned(),
        target_input: target.trim().to_string(),
        target_kind: resolved.kind,
        base_ref_label: resolved.base_label,
        head_ref_label: resolved.head_label,
        base_short_sha: short_sha(&resolved.base_sha),
        base_sha: resolved.base_sha,
        base_tags,
        base_refs,
        head_short_sha: if resolved.is_working_tree {
            WORKING_TREE_TARGET.to_string()
        } else {
            short_sha(&resolved.head_sha)
        },
        head_sha: resolved.head_sha,
        head_tags,
        head_refs,
        is_root_commit: resolved.is_root_commit,
        head_commit,
        commits,
    };

    Ok(LoadedDiff {
        metadata,
        stats,
        files,
        tree,
        raw_diff,
    })
}

/// Best-effort loader for full source files at `head_sha` (or the working tree when
/// `head_sha == WORKING_TREE_TARGET`), used to enrich dependency analysis.
/// Skips deleted/binary files and files exceeding `max_bytes_per_file`.
pub fn load_head_sources(
    repo_root: &Path,
    head_sha: &str,
    files: &[FileDiff],
    max_bytes_per_file: usize,
) -> HashMap<String, String> {
    if head_sha == WORKING_TREE_TARGET {
        return load_working_tree_sources(repo_root, files, max_bytes_per_file);
    }

    let mut sources = HashMap::new();
    for file in files {
        if file.is_binary || file.new_path.is_none() {
            continue;
        }
        let spec = format!("{head_sha}:{}", file.path);
        // Check blob size first with `git cat-file -s` so large files are never read into RAM.
        let size_ok = run_git_bounded(
            repo_root,
            &["cat-file", "-s", "--end-of-options", &spec],
            1024,
        )
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|sz| sz <= max_bytes_per_file)
        .unwrap_or(false);
        if !size_ok {
            continue;
        }

        if let Ok(bytes) = run_git_bytes_bounded(
            repo_root,
            &["cat-file", "blob", "--end-of-options", &spec],
            max_bytes_per_file,
        ) {
            if let Ok(text) = String::from_utf8(bytes) {
                sources.insert(file.path.clone(), text);
            }
        }
    }
    sources
}

fn is_safe_repo_relative_path(rel_path: &str) -> bool {
    if rel_path.is_empty() {
        return false;
    }
    let path = Path::new(rel_path);
    let mut has_component = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_component = true,
            _ => return false,
        }
    }
    has_component
}

fn load_working_tree_sources(
    repo_root: &Path,
    files: &[FileDiff],
    max_bytes_per_file: usize,
) -> HashMap<String, String> {
    let mut sources = HashMap::new();
    for file in files {
        if file.is_binary || file.new_path.is_none() || !is_safe_repo_relative_path(&file.path) {
            continue;
        }
        let full_path = repo_root.join(&file.path);
        // Use symlink_metadata so symlinks (potentially pointing outside repo_root) and special
        // files (FIFOs/devices) are skipped.
        let Ok(meta) = fs::symlink_metadata(&full_path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > max_bytes_per_file as u64 {
            continue;
        }
        let Ok(mut f) = File::open(&full_path) else {
            continue;
        };
        let mut buf = Vec::new();
        let limit = (max_bytes_per_file as u64).saturating_add(1);
        if (&mut f).take(limit).read_to_end(&mut buf).is_err() || buf.len() > max_bytes_per_file {
            continue;
        }
        if let Ok(text) = String::from_utf8(buf) {
            sources.insert(file.path.clone(), text);
        }
    }
    sources
}

fn append_untracked_files_diff(repo_root: &Path, raw_diff: &mut String) -> Result<()> {
    let existing_files = parse_unified_diff(raw_diff);
    let mut seen_paths: HashSet<String> = HashSet::new();
    for f in &existing_files {
        seen_paths.insert(f.path.clone());
        if let Some(ref old) = f.old_path {
            seen_paths.insert(old.clone());
        }
        if let Some(ref new) = f.new_path {
            seen_paths.insert(new.clone());
        }
    }

    let ls_bytes = run_git_bytes_bounded(
        repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        MAX_GIT_STDOUT_BYTES,
    )
    .context("failed to list untracked files")?;

    for entry in ls_bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(rel_path) = std::str::from_utf8(entry) else {
            continue;
        };
        if rel_path.is_empty()
            || rel_path.ends_with('/')
            || seen_paths.contains(rel_path)
            || !is_safe_repo_relative_path(rel_path)
        {
            continue;
        }

        let full_path = repo_root.join(rel_path);
        let Ok(meta) = fs::symlink_metadata(&full_path) else {
            continue;
        };
        let ft = meta.file_type();
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }

        let remaining = MAX_GIT_DIFF_BYTES.saturating_sub(raw_diff.len());
        if remaining == 0 {
            bail!(
                "git diff output exceeded maximum allowed size of {} bytes",
                MAX_GIT_DIFF_BYTES
            );
        }

        let diff_bytes = run_git_bytes_bounded_with_status(
            repo_root,
            &[
                "-c",
                "diff.noprefix=false",
                "-c",
                "diff.mnemonicPrefix=false",
                "diff",
                "--no-index",
                "--unified=3",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--",
                "/dev/null",
                rel_path,
            ],
            remaining,
            true,
        )
        .with_context(|| format!("failed to diff untracked file '{rel_path}'"))?;

        if !diff_bytes.is_empty() {
            let chunk = String::from_utf8_lossy(&diff_bytes);
            if !raw_diff.is_empty() && !raw_diff.ends_with('\n') {
                raw_diff.push('\n');
            }
            raw_diff.push_str(&chunk);
            seen_paths.insert(rel_path.to_string());
        }
    }

    Ok(())
}

struct ResolvedRange {
    kind: TargetKind,
    base_sha: String,
    head_sha: String,
    base_label: String,
    head_label: String,
    is_root_commit: bool,
    is_working_tree: bool,
}

fn resolve_repo_root(repo_path: &Path) -> Result<PathBuf> {
    let out = run_git(repo_path, &["rev-parse", "--show-toplevel"])
        .with_context(|| format!("'{}' is not inside a git repository", repo_path.display()))?;
    Ok(PathBuf::from(out.trim()))
}

fn resolve_target_range(
    repo_root: &Path,
    target: &str,
    explicit_base: Option<&str>,
) -> Result<ResolvedRange> {
    // 0. Special target `NOW`: uncommitted changes in the working tree vs HEAD (or explicit --base)
    if target == WORKING_TREE_TARGET {
        return resolve_working_tree_range(repo_root, explicit_base);
    }

    // 1. Explicit --base
    if let Some(base) = explicit_base {
        let base_sha = rev_parse_commit(repo_root, base)?;
        let head_sha = rev_parse_commit(repo_root, target)?;
        return Ok(ResolvedRange {
            kind: TargetKind::ExplicitBase,
            base_sha,
            head_sha,
            base_label: base.to_string(),
            head_label: target.to_string(),
            is_root_commit: false,
            is_working_tree: false,
        });
    }

    // 2. Three-dot range: A...B (diff from merge-base(A, B) to B)
    if let Some((left_raw, right_raw)) = target.split_once("...") {
        let left = if left_raw.is_empty() { "HEAD" } else { left_raw };
        let right = if right_raw.is_empty() { "HEAD" } else { right_raw };
        let left_sha = rev_parse_commit(repo_root, left)?;
        let right_sha = rev_parse_commit(repo_root, right)?;
        let (base_sha, base_label) = match git_merge_base(repo_root, &left_sha, &right_sha) {
            Some(mb) => (mb, format!("merge-base({left}, {right})")),
            None => (left_sha, left.to_string()),
        };
        return Ok(ResolvedRange {
            kind: TargetKind::Range,
            base_sha,
            head_sha: right_sha,
            base_label,
            head_label: right.to_string(),
            is_root_commit: false,
            is_working_tree: false,
        });
    }

    // 3. Two-dot range: A..B
    if let Some((left_raw, right_raw)) = target.split_once("..") {
        let left = if left_raw.is_empty() { "HEAD" } else { left_raw };
        let right = if right_raw.is_empty() { "HEAD" } else { right_raw };
        let left_sha = rev_parse_commit(repo_root, left)?;
        let right_sha = rev_parse_commit(repo_root, right)?;
        return Ok(ResolvedRange {
            kind: TargetKind::Range,
            base_sha: left_sha,
            head_sha: right_sha,
            base_label: left.to_string(),
            head_label: right.to_string(),
            is_root_commit: false,
            is_working_tree: false,
        });
    }

    // 4. Single ref: resolve to commit first
    let head_sha = rev_parse_commit(repo_root, target)?;

    // Check if target is a branch name (local or remote)
    if is_branch_ref(repo_root, target) {
        if let Some((default_name, default_sha)) = find_default_base_branch(repo_root, target) {
            if let Some(mb) = git_merge_base(repo_root, &default_sha, &head_sha) {
                if mb != head_sha {
                    return Ok(ResolvedRange {
                        kind: TargetKind::Branch,
                        base_sha: mb,
                        head_sha,
                        base_label: format!("merge-base({default_name}, {target})"),
                        head_label: target.to_string(),
                        is_root_commit: false,
                        is_working_tree: false,
                    });
                }
            }
        }
        // Fallback when target IS the default branch or has no distinct merge-base: tip commit diff
        return resolve_single_commit_diff(repo_root, &head_sha, target, TargetKind::Branch);
    }

    // 5. Commit SHA / tag / HEAD / revspec
    resolve_single_commit_diff(repo_root, &head_sha, target, TargetKind::Commit)
}

fn resolve_working_tree_range(
    repo_root: &Path,
    explicit_base: Option<&str>,
) -> Result<ResolvedRange> {
    if let Some(base) = explicit_base {
        let base_sha = rev_parse_commit(repo_root, base)?;
        return Ok(ResolvedRange {
            kind: TargetKind::WorkingTree,
            base_sha,
            head_sha: WORKING_TREE_TARGET.to_string(),
            base_label: base.to_string(),
            head_label: WORKING_TREE_TARGET.to_string(),
            is_root_commit: false,
            is_working_tree: true,
        });
    }

    match rev_parse_commit(repo_root, "HEAD") {
        Ok(head_sha) => Ok(ResolvedRange {
            kind: TargetKind::WorkingTree,
            base_sha: head_sha,
            head_sha: WORKING_TREE_TARGET.to_string(),
            base_label: "HEAD".to_string(),
            head_label: WORKING_TREE_TARGET.to_string(),
            is_root_commit: false,
            is_working_tree: true,
        }),
        Err(err) => {
            // Handle an unborn HEAD (fresh repository with no commits yet) by diffing against the empty tree.
            if run_git(repo_root, &["symbolic-ref", "--quiet", "HEAD"]).is_ok() {
                Ok(ResolvedRange {
                    kind: TargetKind::WorkingTree,
                    base_sha: EMPTY_TREE_SHA.to_string(),
                    head_sha: WORKING_TREE_TARGET.to_string(),
                    base_label: "empty-tree (unborn HEAD)".to_string(),
                    head_label: WORKING_TREE_TARGET.to_string(),
                    is_root_commit: true,
                    is_working_tree: true,
                })
            } else {
                Err(err)
            }
        }
    }
}

fn resolve_single_commit_diff(
    repo_root: &Path,
    head_sha: &str,
    head_label: &str,
    kind: TargetKind,
) -> Result<ResolvedRange> {
    let parent_spec = format!("{head_sha}^");
    match rev_parse_commit(repo_root, &parent_spec) {
        Ok(parent_sha) => Ok(ResolvedRange {
            kind,
            base_sha: parent_sha,
            head_sha: head_sha.to_string(),
            base_label: format!("{head_label}^"),
            head_label: head_label.to_string(),
            is_root_commit: false,
            is_working_tree: false,
        }),
        Err(_) => Ok(ResolvedRange {
            kind,
            base_sha: EMPTY_TREE_SHA.to_string(),
            head_sha: head_sha.to_string(),
            base_label: "empty-tree (root commit)".to_string(),
            head_label: head_label.to_string(),
            is_root_commit: true,
            is_working_tree: false,
        }),
    }
}

fn is_branch_ref(repo_root: &Path, name: &str) -> bool {
    let local = format!("refs/heads/{name}");
    if run_git(
        repo_root,
        &["show-ref", "--verify", "--quiet", "--end-of-options", &local],
    )
    .is_ok()
    {
        return true;
    }
    let remote = format!("refs/remotes/{name}");
    run_git(
        repo_root,
        &["show-ref", "--verify", "--quiet", "--end-of-options", &remote],
    )
    .is_ok()
}

fn find_default_base_branch(repo_root: &Path, target_branch: &str) -> Option<(String, String)> {
    let mut candidates: Vec<String> = Vec::new();

    // 1. origin/HEAD symbolic ref if configured
    if let Ok(sym) = run_git(repo_root, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]) {
        let trimmed = sym.trim();
        if let Some(short) = trimmed.strip_prefix("refs/remotes/origin/") {
            candidates.push(short.to_string());
        }
        if let Some(short_remote) = trimmed.strip_prefix("refs/remotes/") {
            candidates.push(short_remote.to_string());
        }
    }

    // 2. Standard default branches
    for name in ["main", "master", "origin/main", "origin/master"] {
        if !candidates.iter().any(|c| c == name) {
            candidates.push(name.to_string());
        }
    }

    // 3. Current HEAD branch as last resort if distinct from target
    if let Ok(head_branch) = run_git(repo_root, &["symbolic-ref", "--short", "--quiet", "HEAD"]) {
        let hb = head_branch.trim();
        if !hb.is_empty() && !candidates.iter().any(|c| c == hb) {
            candidates.push(hb.to_string());
        }
    }

    for candidate in candidates {
        if candidate == target_branch
            || candidate.strip_prefix("origin/") == Some(target_branch)
            || target_branch.strip_prefix("origin/") == Some(candidate.as_str())
        {
            continue;
        }
        if let Ok(sha) = rev_parse_commit(repo_root, &candidate) {
            return Some((candidate, sha));
        }
    }
    None
}

fn rev_parse_commit(repo_root: &Path, ref_str: &str) -> Result<String> {
    let spec = format!("{ref_str}^{{commit}}");
    let out = run_git(repo_root, &["rev-parse", "--verify", "--end-of-options", &spec])
        .with_context(|| format!("could not resolve git commit '{ref_str}'"))?;
    Ok(out.trim().to_string())
}

fn git_merge_base(repo_root: &Path, a: &str, b: &str) -> Option<String> {
    run_git(repo_root, &["merge-base", "--end-of-options", a, b])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_commit_refs_and_tags(repo_root: &Path, sha: &str) -> (Vec<String>, Vec<String>) {
    if sha.is_empty() || sha == EMPTY_TREE_SHA {
        return (Vec::new(), Vec::new());
    }
    let points_at = format!("--points-at={sha}");
    let out = match run_git_lossy(
        repo_root,
        &[
            "for-each-ref",
            "--sort=refname",
            &points_at,
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    ) {
        Ok(s) => s,
        Err(_) => return (Vec::new(), Vec::new()),
    };

    let mut local_branches = Vec::new();
    let mut remote_branches = Vec::new();
    let mut tags = Vec::new();

    for line in out.lines() {
        let refname = line.trim_end_matches('\r').trim();
        if refname.is_empty() {
            continue;
        }
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            if !name.is_empty() {
                local_branches.push(name.to_string());
            }
        } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
            if !name.is_empty() && !name.ends_with("/HEAD") {
                remote_branches.push(name.to_string());
            }
        } else if let Some(name) = refname.strip_prefix("refs/tags/") {
            if !name.is_empty() {
                tags.push(name.to_string());
            }
        }
    }

    let mut all_refs =
        Vec::with_capacity(local_branches.len() + remote_branches.len() + tags.len());
    all_refs.extend(local_branches);
    all_refs.extend(remote_branches);
    all_refs.extend(tags.iter().cloned());

    (all_refs, tags)
}

fn read_commit_info(repo_root: &Path, sha: &str) -> Result<CommitInfo> {
    let fmt = "%H%x1f%h%x1f%s%x1f%an%x1f%ae%x1f%aI%x1f%b";
    let out = run_git_lossy(
        repo_root,
        &["show", "-s", &format!("--format={fmt}"), "--end-of-options", sha],
    )
    .with_context(|| format!("failed to read commit metadata for '{sha}'"))?;
    parse_commit_record(&out)
        .ok_or_else(|| anyhow!("unexpected git show output for commit '{sha}'"))
}

fn read_commit_range(repo_root: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<CommitInfo>> {
    if base_sha == head_sha {
        return Ok(Vec::new());
    }
    let range = format!("{base_sha}..{head_sha}");
    let fmt = "%H%x1f%h%x1f%s%x1f%an%x1f%ae%x1f%aI%x1f%b%x1e";
    let out = run_git_lossy(
        repo_root,
        &[
            "log",
            "--max-count=100",
            &format!("--format={fmt}"),
            "--end-of-options",
            &range,
        ],
    )?;
    let mut commits = Vec::new();
    for rec in out.split('\x1e') {
        let trimmed = rec.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(info) = parse_commit_record(trimmed) {
            commits.push(info);
        }
    }
    Ok(commits)
}

fn parse_commit_record(record: &str) -> Option<CommitInfo> {
    let parts: Vec<&str> = record.split('\x1f').collect();
    if parts.len() < 6 {
        return None;
    }
    let body = parts
        .get(6)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Some(CommitInfo {
        sha: parts[0].trim().to_string(),
        short_sha: parts[1].trim().to_string(),
        subject: parts[2].trim().to_string(),
        author_name: parts[3].trim().to_string(),
        author_email: parts[4].trim().to_string(),
        timestamp: parts[5].trim().to_string(),
        body,
    })
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn run_git(repo_path: &Path, args: &[&str]) -> Result<String> {
    run_git_bounded(repo_path, args, MAX_GIT_STDOUT_BYTES)
}

fn run_git_lossy(repo_path: &Path, args: &[&str]) -> Result<String> {
    run_git_bounded(repo_path, args, MAX_GIT_STDOUT_BYTES)
}

fn run_git_bounded(repo_path: &Path, args: &[&str], max_stdout_bytes: usize) -> Result<String> {
    let bytes = run_git_bytes_bounded(repo_path, args, max_stdout_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes_bounded(
    repo_path: &Path,
    args: &[&str],
    max_stdout_bytes: usize,
) -> Result<Vec<u8>> {
    run_git_bytes_bounded_with_status(repo_path, args, max_stdout_bytes, false)
}

fn run_git_bytes_bounded_with_status(
    repo_path: &Path,
    args: &[&str],
    max_stdout_bytes: usize,
    allow_exit_code_1: bool,
) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("--no-pager")
        .current_dir(repo_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to execute git {:?}", args))?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to capture git stdout"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("failed to capture git stderr"))?;

    let (stdout_res, stderr_res) = std::thread::scope(|s| {
        let out_handle = s.spawn(move || -> std::io::Result<(Vec<u8>, bool)> {
            let mut buf = Vec::new();
            let limit = (max_stdout_bytes as u64).saturating_add(1);
            (&mut stdout_pipe).take(limit).read_to_end(&mut buf)?;
            let exceeded = buf.len() > max_stdout_bytes;
            if exceeded {
                buf.truncate(max_stdout_bytes);
            }
            drop(stdout_pipe);
            Ok((buf, exceeded))
        });

        let err_handle = s.spawn(move || -> std::io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            (&mut stderr_pipe)
                .take(MAX_GIT_STDERR_BYTES as u64)
                .read_to_end(&mut buf)?;
            // Drain any remaining stderr in a small buffer so the child never blocks on pipe writes.
            let mut discard = [0u8; 4096];
            while let Ok(n) = stderr_pipe.read(&mut discard) {
                if n == 0 {
                    break;
                }
            }
            Ok(buf)
        });

        let out_r = out_handle
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("git stdout reader panicked")));
        let err_r = err_handle
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("git stderr reader panicked")));
        (out_r, err_r)
    });

    let (stdout_bytes, stdout_exceeded) =
        stdout_res.with_context(|| format!("failed reading stdout from git {:?}", args))?;
    let stderr_bytes = stderr_res.unwrap_or_default();

    if stdout_exceeded {
        let _ = child.kill();
        let _ = child.wait();
        bail!(
            "git {} output exceeded maximum allowed size of {} bytes",
            args.join(" "),
            max_stdout_bytes
        );
    }

    let status = child
        .wait()
        .with_context(|| format!("failed waiting for git {:?}", args))?;
    let status_ok = status.success() || (allow_exit_code_1 && status.code() == Some(1));
    if !status_ok {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(stdout_bytes)
}
