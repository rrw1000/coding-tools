use crate::diff::{FileDiff, FileStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A node in the hierarchical directory tree of changed files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TreeNode {
    Directory {
        name: String,
        path: String,
        file_count: usize,
        additions: usize,
        deletions: usize,
        children: Vec<TreeNode>,
    },
    File {
        name: String,
        path: String,
        file_id: String,
        file_index: usize,
        status: FileStatus,
        is_binary: bool,
        additions: usize,
        deletions: usize,
    },
}

#[derive(Default)]
struct DirBuilder {
    subdirs: BTreeMap<String, DirBuilder>,
    files: Vec<FileEntry>,
}

struct FileEntry {
    name: String,
    path: String,
    file_id: String,
    file_index: usize,
    status: FileStatus,
    is_binary: bool,
    additions: usize,
    deletions: usize,
}

/// Build a sorted hierarchical directory tree from a slice of `FileDiff`s.
///
/// Directories come before files at each level, both sorted alphabetically.
/// Directory nodes aggregate `file_count`, `additions`, and `deletions` from all descendants.
pub fn build_directory_tree(files: &[FileDiff]) -> Vec<TreeNode> {
    let mut root = DirBuilder::default();

    for file in files {
        let parts: Vec<&str> = file
            .path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            continue;
        }

        let mut current = &mut root;
        for dir_part in &parts[..parts.len() - 1] {
            current = current.subdirs.entry((*dir_part).to_string()).or_default();
        }

        let name = parts[parts.len() - 1].to_string();
        current.files.push(FileEntry {
            name,
            path: file.path.clone(),
            file_id: file.id.clone(),
            file_index: file.index,
            status: file.status,
            is_binary: file.is_binary,
            additions: file.additions,
            deletions: file.deletions,
        });
    }

    finalize_dir(&mut root, "")
}

fn finalize_dir(builder: &mut DirBuilder, prefix: &str) -> Vec<TreeNode> {
    let mut nodes = Vec::new();

    for (dir_name, subdir) in &mut builder.subdirs {
        let dir_path = if prefix.is_empty() {
            dir_name.clone()
        } else {
            format!("{prefix}/{dir_name}")
        };
        let children = finalize_dir(subdir, &dir_path);
        let (file_count, additions, deletions) = sum_nodes(&children);
        nodes.push(TreeNode::Directory {
            name: dir_name.clone(),
            path: dir_path,
            file_count,
            additions,
            deletions,
            children,
        });
    }

    builder.files.sort_by(|a, b| a.name.cmp(&b.name));
    for f in builder.files.drain(..) {
        nodes.push(TreeNode::File {
            name: f.name,
            path: f.path,
            file_id: f.file_id,
            file_index: f.file_index,
            status: f.status,
            is_binary: f.is_binary,
            additions: f.additions,
            deletions: f.deletions,
        });
    }

    nodes
}

fn sum_nodes(nodes: &[TreeNode]) -> (usize, usize, usize) {
    let mut file_count = 0usize;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for node in nodes {
        match node {
            TreeNode::Directory {
                file_count: fc,
                additions: a,
                deletions: d,
                ..
            } => {
                file_count += fc;
                additions += a;
                deletions += d;
            }
            TreeNode::File {
                additions: a,
                deletions: d,
                ..
            } => {
                file_count += 1;
                additions += a;
                deletions += d;
            }
        }
    }
    (file_count, additions, deletions)
}

/// Render the directory tree into a concise plain-text outline for LLM/agent prompts.
pub fn format_tree_outline(nodes: &[TreeNode]) -> String {
    let mut out = String::new();
    format_nodes(nodes, 0, &mut out);
    out
}

fn format_nodes(nodes: &[TreeNode], depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    for node in nodes {
        match node {
            TreeNode::Directory {
                name,
                file_count,
                additions,
                deletions,
                children,
                ..
            } => {
                out.push_str(&format!(
                    "{indent}{name}/ ({file_count} files, +{additions} -{deletions})\n"
                ));
                format_nodes(children, depth + 1, out);
            }
            TreeNode::File {
                name,
                status,
                additions,
                deletions,
                is_binary,
                ..
            } => {
                if *is_binary {
                    out.push_str(&format!("{indent}{name} [{} binary]\n", status.as_str()));
                } else {
                    out.push_str(&format!(
                        "{indent}{name} [{} +{additions} -{deletions}]\n",
                        status.as_str()
                    ));
                }
            }
        }
    }
}
