use serde::{Deserialize, Serialize};

/// Status of a changed file in the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    Binary,
}

impl FileStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
            FileStatus::Copied => "copied",
            FileStatus::Binary => "binary",
        }
    }
}

/// Kind of line inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineKind {
    Context,
    Added,
    Deleted,
    NoNewline,
}

/// A single line inside a diff hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub content: String,
}

/// A single hunk (`@@ ... @@`) inside a file diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub index: usize,
    pub header: String,
    pub section_heading: Option<String>,
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<DiffLine>,
}

/// Structured diff for a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub id: String,
    pub index: usize,
    pub path: String,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: FileStatus,
    pub is_binary: bool,
    pub language: String,
    pub additions: usize,
    pub deletions: usize,
    pub hunks: Vec<DiffHunk>,
}

/// Aggregate statistics for an entire diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub added_files: usize,
    pub modified_files: usize,
    pub deleted_files: usize,
    pub renamed_files: usize,
    pub binary_files: usize,
}

impl DiffStats {
    pub fn from_files(files: &[FileDiff]) -> Self {
        let mut stats = Self {
            files_changed: files.len(),
            ..Default::default()
        };
        for f in files {
            stats.additions += f.additions;
            stats.deletions += f.deletions;
            if f.is_binary {
                stats.binary_files += 1;
            }
            match f.status {
                FileStatus::Added => stats.added_files += 1,
                FileStatus::Modified => stats.modified_files += 1,
                FileStatus::Deleted => stats.deleted_files += 1,
                FileStatus::Renamed | FileStatus::Copied => stats.renamed_files += 1,
                FileStatus::Binary => {}
            }
        }
        stats
    }
}

/// Parse git unified diff output (`git diff --unified=3 --find-renames --no-color`) into structured `FileDiff` entries.
pub fn parse_unified_diff(raw: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if !line.starts_with("diff --git ") {
            i += 1;
            continue;
        }

        let (header_old, header_new) = parse_diff_git_header(line);
        let mut old_path = header_old;
        let mut new_path = header_new;
        let mut status = FileStatus::Modified;
        let mut is_binary = false;
        let mut saw_new_file = false;
        let mut saw_deleted_file = false;
        let mut saw_rename = false;
        let mut saw_copy = false;
        let mut hunks: Vec<DiffHunk> = Vec::new();
        let mut additions = 0usize;
        let mut deletions = 0usize;

        i += 1;

        // Parse extended headers until next `diff --git ` or hunk `@@ `
        while i < lines.len() && !lines[i].starts_with("diff --git ") {
            let cur = lines[i];

            if cur.starts_with("new file mode ") {
                saw_new_file = true;
                status = FileStatus::Added;
                i += 1;
                continue;
            }
            if cur.starts_with("deleted file mode ") {
                saw_deleted_file = true;
                status = FileStatus::Deleted;
                i += 1;
                continue;
            }
            if let Some(rest) = cur.strip_prefix("rename from ") {
                saw_rename = true;
                status = FileStatus::Renamed;
                old_path = Some(unquote_git_path(rest.trim()));
                i += 1;
                continue;
            }
            if let Some(rest) = cur.strip_prefix("rename to ") {
                saw_rename = true;
                status = FileStatus::Renamed;
                new_path = Some(unquote_git_path(rest.trim()));
                i += 1;
                continue;
            }
            if let Some(rest) = cur.strip_prefix("copy from ") {
                saw_copy = true;
                status = FileStatus::Copied;
                old_path = Some(unquote_git_path(rest.trim()));
                i += 1;
                continue;
            }
            if let Some(rest) = cur.strip_prefix("copy to ") {
                saw_copy = true;
                status = FileStatus::Copied;
                new_path = Some(unquote_git_path(rest.trim()));
                i += 1;
                continue;
            }
            if cur.starts_with("Binary files ") || cur == "GIT binary patch" {
                is_binary = true;
                i += 1;
                // Skip any binary patch body lines until next `diff --git `
                if cur == "GIT binary patch" {
                    while i < lines.len() && !lines[i].starts_with("diff --git ") {
                        i += 1;
                    }
                }
                continue;
            }
            if let Some(rest) = cur.strip_prefix("--- ") {
                let p = parse_minus_plus_path(rest);
                if p.is_none() {
                    saw_new_file = true;
                    status = FileStatus::Added;
                    old_path = None;
                } else {
                    old_path = p;
                }
                i += 1;
                continue;
            }
            if let Some(rest) = cur.strip_prefix("+++ ") {
                let p = parse_minus_plus_path(rest);
                if p.is_none() {
                    saw_deleted_file = true;
                    status = FileStatus::Deleted;
                    new_path = None;
                } else {
                    new_path = p;
                }
                i += 1;
                continue;
            }
            if cur.starts_with("@@ ") {
                let (hunk, next_i, hunk_add, hunk_del) = parse_hunk(&lines, i, hunks.len());
                additions += hunk_add;
                deletions += hunk_del;
                hunks.push(hunk);
                i = next_i;
                continue;
            }

            // Other header lines (index, old mode, new mode, similarity index, dissimilarity index)
            i += 1;
        }

        if saw_new_file {
            old_path = None;
            status = FileStatus::Added;
        } else if saw_deleted_file {
            new_path = None;
            status = FileStatus::Deleted;
        } else if saw_rename {
            status = FileStatus::Renamed;
        } else if saw_copy {
            status = FileStatus::Copied;
        } else if is_binary {
            status = FileStatus::Binary;
        }

        let display_path = new_path
            .clone()
            .or_else(|| old_path.clone())
            .unwrap_or_else(|| format!("unknown-{}", files.len()));

        let index = files.len();
        let language = detect_language(&display_path).to_string();

        files.push(FileDiff {
            id: format!("file-{index}"),
            index,
            path: display_path,
            old_path,
            new_path,
            status,
            is_binary,
            language,
            additions,
            deletions,
            hunks,
        });
    }

    files
}

fn parse_hunk(lines: &[&str], start_idx: usize, hunk_index: usize) -> (DiffHunk, usize, usize, usize) {
    let header_line = lines[start_idx];
    let (old_start, old_count, new_start, new_count, section_heading) = parse_hunk_header(header_line);

    let mut old_ln = old_start;
    let mut new_ln = new_start;
    let mut hunk_lines = Vec::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;

    let mut i = start_idx + 1;
    while i < lines.len() {
        let cur = lines[i];
        if cur.starts_with("diff --git ") || cur.starts_with("@@ ") {
            break;
        }
        if let Some(rest) = cur.strip_prefix('+') {
            hunk_lines.push(DiffLine {
                kind: LineKind::Added,
                old_line: None,
                new_line: Some(new_ln),
                content: rest.to_string(),
            });
            new_ln = new_ln.saturating_add(1);
            additions += 1;
        } else if let Some(rest) = cur.strip_prefix('-') {
            hunk_lines.push(DiffLine {
                kind: LineKind::Deleted,
                old_line: Some(old_ln),
                new_line: None,
                content: rest.to_string(),
            });
            old_ln = old_ln.saturating_add(1);
            deletions += 1;
        } else if let Some(rest) = cur.strip_prefix(' ') {
            hunk_lines.push(DiffLine {
                kind: LineKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                content: rest.to_string(),
            });
            old_ln = old_ln.saturating_add(1);
            new_ln = new_ln.saturating_add(1);
        } else if cur.starts_with('\\') {
            hunk_lines.push(DiffLine {
                kind: LineKind::NoNewline,
                old_line: None,
                new_line: None,
                content: cur.to_string(),
            });
        } else if cur.is_empty() {
            // Empty context line when trailing space was stripped
            hunk_lines.push(DiffLine {
                kind: LineKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                content: String::new(),
            });
            old_ln = old_ln.saturating_add(1);
            new_ln = new_ln.saturating_add(1);
        } else {
            break;
        }
        i += 1;
    }

    (
        DiffHunk {
            index: hunk_index,
            header: header_line.to_string(),
            section_heading,
            old_start,
            old_count,
            new_start,
            new_count,
            lines: hunk_lines,
        },
        i,
        additions,
        deletions,
    )
}

fn parse_hunk_header(header: &str) -> (usize, usize, usize, usize, Option<String>) {
    // Format: @@ -old_start[,old_count] +new_start[,new_count] @@ [section]
    let after_first = header.strip_prefix("@@ ").unwrap_or(header);
    let (ranges_part, heading) = match after_first.find(" @@") {
        Some(pos) => {
            let ranges = &after_first[..pos];
            let tail = after_first[pos + 3..].trim();
            let heading = if tail.is_empty() {
                None
            } else {
                Some(tail.to_string())
            };
            (ranges, heading)
        }
        None => (after_first, None),
    };

    let mut old_start = 1usize;
    let mut old_count = 0usize;
    let mut new_start = 1usize;
    let mut new_count = 0usize;

    for token in ranges_part.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            let (s, c) = parse_range_pair(rest);
            old_start = s;
            old_count = c;
        } else if let Some(rest) = token.strip_prefix('+') {
            let (s, c) = parse_range_pair(rest);
            new_start = s;
            new_count = c;
        }
    }

    (old_start, old_count, new_start, new_count, heading)
}

fn parse_range_pair(s: &str) -> (usize, usize) {
    if let Some((a, b)) = s.split_once(',') {
        (a.parse().unwrap_or(1), b.parse().unwrap_or(0))
    } else {
        (s.parse().unwrap_or(1), 1)
    }
}

fn parse_diff_git_header(line: &str) -> (Option<String>, Option<String>) {
    let rest = line.strip_prefix("diff --git ").unwrap_or(line).trim();
    let tokens = split_git_header_paths(rest);
    if tokens.len() >= 2 {
        let old = strip_ab_prefix(&tokens[0], "a/");
        let new = strip_ab_prefix(&tokens[1], "b/");
        (Some(old), Some(new))
    } else {
        (None, None)
    }
}

fn split_git_header_paths(input: &str) -> Vec<String> {
    let bytes = input.as_bytes();

    // Case 1: First path is C-quoted (`"a/..." ...`).
    if input.starts_with('"') {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                i += 1;
                break;
            }
            i += 1;
        }
        let first = unquote_git_path(&input[..i]);
        let rest = input[i..].trim_start_matches(' ');
        if rest.is_empty() {
            return vec![first];
        }
        let second = if rest.starts_with('"') {
            unquote_git_path(rest)
        } else {
            rest.to_string()
        };
        return vec![first, second];
    }

    // Case 2: First path is unquoted, second path is C-quoted (`a/... "b/..."`).
    // Git always quotes paths containing `"`, so an unquoted first path never contains `"`.
    if input.ends_with('"') {
        if let Some(pos) = input.find(" \"") {
            let first = input[..pos].to_string();
            let second = unquote_git_path(&input[pos + 1..]);
            return vec![first, second];
        }
    }

    // Case 3: Both paths unquoted and identical (`a/<P> b/<P>`).
    // Exact midpoint check handles any number of `" b/"` substrings inside `<P>`.
    if input.len() >= 5 && input.len() % 2 == 1 {
        let mid = (input.len() - 1) / 2;
        if bytes[mid] == b' ' {
            let left = &input[..mid];
            let right = &input[mid + 1..];
            if let (Some(lp), Some(rp)) = (left.strip_prefix("a/"), right.strip_prefix("b/")) {
                if lp == rp {
                    return vec![left.to_string(), right.to_string()];
                }
            }
        }
    }

    // Case 4: Both paths unquoted and distinct (e.g. rename/copy).
    // Score all `" b/"` boundaries by longest common prefix of the stripped paths (breaking ties
    // by closeness to the midpoint) so paths containing `" b/"` split at the true boundary.
    let mut best_pos: Option<(usize, usize, usize)> = None;
    let mut search_from = 0;
    let mid = input.len() / 2;
    while let Some(rel) = input[search_from..].find(" b/") {
        let pos = search_from + rel;
        let left = &input[..pos];
        let right = &input[pos + 1..];
        let lp = left.strip_prefix("a/").unwrap_or(left);
        let rp = right.strip_prefix("b/").unwrap_or(right);
        let lcp = lp
            .bytes()
            .zip(rp.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let dist = pos.abs_diff(mid);
        let better = match best_pos {
            None => true,
            Some((_, best_lcp, best_dist)) => {
                lcp > best_lcp || (lcp == best_lcp && dist < best_dist)
            }
        };
        if better {
            best_pos = Some((pos, lcp, dist));
        }
        search_from = pos + 1;
    }

    if let Some((pos, _, _)) = best_pos {
        return vec![input[..pos].to_string(), input[pos + 1..].to_string()];
    }

    // Fallback for non-standard prefixes: check identical halves or split whitespace
    if input.len() >= 3 && input.len() % 2 == 1 {
        let mid = (input.len() - 1) / 2;
        if bytes[mid] == b' ' && input[..mid] == input[mid + 1..] {
            return vec![input[..mid].to_string(), input[mid + 1..].to_string()];
        }
    }
    input.split_whitespace().map(|s| s.to_string()).collect()
}

fn parse_minus_plus_path(rest: &str) -> Option<String> {
    let trimmed = rest.split('\t').next().unwrap_or(rest).trim();
    if trimmed == "/dev/null" {
        return None;
    }
    let unquoted = unquote_git_path(trimmed);
    let cleaned = if let Some(s) = unquoted.strip_prefix("a/") {
        s.to_string()
    } else if let Some(s) = unquoted.strip_prefix("b/") {
        s.to_string()
    } else {
        unquoted
    };
    Some(cleaned)
}

fn strip_ab_prefix(path: &str, prefix: &str) -> String {
    path.strip_prefix(prefix).unwrap_or(path).to_string()
}

/// Unquote a C-style quoted git path (including octal byte escapes).
pub fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2) {
        return trimmed.to_string();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'"' => {
                    out.push(b'"');
                    i += 1;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 1;
                }
                c if (b'0'..=b'7').contains(&c) => {
                    let mut val: u8 = c - b'0';
                    i += 1;
                    for _ in 0..2 {
                        if i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                            val = val.wrapping_mul(8).wrapping_add(bytes[i] - b'0');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val);
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Detect programming language identifier from a file path.
pub fn detect_language(path: &str) -> &'static str {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    match file_name {
        "Dockerfile" | "Containerfile" => return "dockerfile",
        "Makefile" | "GNUmakefile" => return "makefile",
        "Cargo.toml" | "Cargo.lock" => return "toml",
        _ => {}
    }
    let ext = match file_name.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => return "text",
    };
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "py" | "pyi" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" | "svg" => "xml",
        "html" | "htm" => "html",
        "css" | "scss" | "sass" | "less" => "css",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "shell",
        "sql" => "sql",
        "proto" => "protobuf",
        _ => "text",
    }
}
