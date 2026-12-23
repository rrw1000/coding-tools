use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;
use vdiff::diff::{parse_unified_diff, FileStatus, LineKind};
use vdiff::git::{load_diff, validate_single_ref, validate_target_expr, TargetKind, EMPTY_TREE_SHA};
use vdiff::tree::{build_directory_tree, format_tree_outline, TreeNode};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_test_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init", "-b", "main"]);
    dir
}

#[test]
fn rejects_invalid_and_dash_prefixed_refs() {
    assert!(validate_single_ref("-evil").is_err());
    assert!(validate_single_ref("--upload-pack=sh").is_err());
    assert!(validate_single_ref("").is_err());
    assert!(validate_single_ref("main branch").is_err());
    assert!(validate_single_ref("a..b").is_err());

    assert!(validate_target_expr("-n").is_err());
    assert!(validate_target_expr("--stat").is_err());
    assert!(validate_target_expr("main..-evil").is_err());
    assert!(validate_target_expr("main...-evil").is_err());

    assert!(validate_target_expr("HEAD").is_ok());
    assert!(validate_target_expr("feature/auth-v2").is_ok());
    assert!(validate_target_expr("main..feature/auth-v2").is_ok());
    assert!(validate_target_expr("main...feature/auth-v2").is_ok());
}

#[test]
fn resolves_root_commit_single_commit_branch_ranges_and_explicit_base() {
    let repo = init_test_repo();
    let p = repo.path();

    // Commit 1 (root commit)
    fs::create_dir_all(p.join("src")).unwrap();
    fs::write(p.join("README.md"), "# Demo Repo\n").unwrap();
    fs::write(p.join("src/lib.rs"), "pub fn greet() -> &'static str {\n    \"hello\"\n}\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "Initial commit"]);
    let root_sha = git(p, &["rev-parse", "HEAD"]);

    // Verify root commit diffs against EMPTY_TREE_SHA
    let root_diff = load_diff(p, &root_sha, None).expect("root commit diff");
    assert!(root_diff.metadata.is_root_commit);
    assert_eq!(root_diff.metadata.base_sha, EMPTY_TREE_SHA);
    assert_eq!(root_diff.metadata.target_kind, TargetKind::Commit);
    assert_eq!(root_diff.files.len(), 2);
    assert!(root_diff.files.iter().all(|f| f.status == FileStatus::Added));

    // Commit 2 on main
    fs::write(p.join("README.md"), "# Demo Repo\n\nUpdated docs.\n").unwrap();
    git(p, &["add", "README.md"]);
    git(p, &["commit", "-m", "Update README"]);
    let main_sha = git(p, &["rev-parse", "HEAD"]);

    // Target = "main" (default branch itself) should fall back to tip commit diff (root..main)
    let main_diff = load_diff(p, "main", None).expect("main branch fallback");
    assert_eq!(main_diff.metadata.base_sha, root_sha);
    assert_eq!(main_diff.metadata.head_sha, main_sha);
    assert_eq!(main_diff.files.len(), 1);
    assert_eq!(main_diff.files[0].path, "README.md");

    // Feature branch with 2 commits
    git(p, &["checkout", "-b", "feature/math"]);
    fs::write(p.join("src/math.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    git(p, &["add", "src/math.rs"]);
    git(p, &["commit", "-m", "Add math module"]);
    let feat_c1 = git(p, &["rev-parse", "HEAD"]);

    fs::write(
        p.join("src/lib.rs"),
        "pub mod math;\npub fn greet() -> &'static str {\n    \"hello math\"\n}\n",
    )
    .unwrap();
    git(p, &["add", "src/lib.rs"]);
    git(p, &["commit", "-m", "Wire math module into lib"]);
    let feat_c2 = git(p, &["rev-parse", "HEAD"]);

    // Advance main so merge-base is distinct from main's new tip
    git(p, &["checkout", "main"]);
    fs::write(p.join("CHANGELOG.md"), "v0.1.0\n").unwrap();
    git(p, &["add", "CHANGELOG.md"]);
    git(p, &["commit", "-m", "Add changelog on main"]);

    // Branch diff: feature/math should diff merge-base(main, feature/math) .. feature/math
    let branch_diff = load_diff(p, "feature/math", None).expect("branch diff");
    assert_eq!(branch_diff.metadata.target_kind, TargetKind::Branch);
    assert_eq!(branch_diff.metadata.base_sha, main_sha);
    assert_eq!(branch_diff.metadata.head_sha, feat_c2);
    assert_eq!(branch_diff.metadata.commits.len(), 2);
    assert_eq!(branch_diff.files.len(), 2);
    assert!(branch_diff.files.iter().any(|f| f.path == "src/math.rs"));
    assert!(branch_diff.files.iter().any(|f| f.path == "src/lib.rs"));

    // Two-dot range A..B
    let range_diff = load_diff(p, &format!("{feat_c1}..{feat_c2}"), None).expect("range diff");
    assert_eq!(range_diff.metadata.target_kind, TargetKind::Range);
    assert_eq!(range_diff.files.len(), 1);
    assert_eq!(range_diff.files[0].path, "src/lib.rs");

    // Three-dot range main...feature/math
    let three_dot = load_diff(p, "main...feature/math", None).expect("three-dot diff");
    assert_eq!(three_dot.metadata.target_kind, TargetKind::Range);
    assert_eq!(three_dot.metadata.base_sha, main_sha);
    assert_eq!(three_dot.metadata.head_sha, feat_c2);
    assert_eq!(three_dot.files.len(), 2);

    // Explicit --base
    let explicit = load_diff(p, &feat_c2, Some(&root_sha)).expect("explicit base diff");
    assert_eq!(explicit.metadata.target_kind, TargetKind::ExplicitBase);
    assert_eq!(explicit.metadata.base_sha, root_sha);
    assert_eq!(explicit.metadata.head_sha, feat_c2);
    assert_eq!(explicit.files.len(), 3);

    // Reject combining --base with range
    assert!(load_diff(p, "main..feature/math", Some(&root_sha)).is_err());

    // Reject dash-prefixed target in load_diff
    assert!(load_diff(p, "--stat", None).is_err());
}

#[test]
fn parses_unified_diff_with_add_mod_del_rename_binary_and_builds_directory_tree() {
    let raw = r#"diff --git a/src/added.rs b/src/added.rs
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/src/added.rs
@@ -0,0 +1,3 @@
+pub fn alpha() -> usize {
+    42
+}
diff --git a/src/api/handler.rs b/src/api/handler.rs
index 2222222..3333333 100644
--- a/src/api/handler.rs
+++ b/src/api/handler.rs
@@ -10,4 +10,5 @@ fn handle() {
     let x = 1;
-    let y = 2;
+    let y = 20;
+    let z = x + y;
     println!("{z}");
\ No newline at end of file
diff --git a/old_name.txt b/docs/new_name.txt
similarity index 90%
rename from old_name.txt
rename to docs/new_name.txt
index 4444444..5555555 100644
--- a/old_name.txt
+++ b/docs/new_name.txt
@@ -1 +1 @@
-old text
+new text
diff --git a/obsolete.py b/obsolete.py
deleted file mode 100644
index 6666666..0000000
--- a/obsolete.py
+++ /dev/null
@@ -1,2 +0,0 @@
-def gone():
-    pass
diff --git a/assets/logo.png b/assets/logo.png
new file mode 100644
index 0000000..7777777
Binary files /dev/null and b/assets/logo.png differ
"#;

    let files = parse_unified_diff(raw);
    assert_eq!(files.len(), 5);

    assert_eq!(files[0].path, "src/added.rs");
    assert_eq!(files[0].status, FileStatus::Added);
    assert_eq!(files[0].additions, 3);
    assert_eq!(files[0].deletions, 0);
    assert_eq!(files[0].language, "rust");

    assert_eq!(files[1].path, "src/api/handler.rs");
    assert_eq!(files[1].status, FileStatus::Modified);
    assert_eq!(files[1].additions, 2);
    assert_eq!(files[1].deletions, 1);
    assert_eq!(files[1].hunks[0].section_heading.as_deref(), Some("fn handle() {"));
    assert!(files[1].hunks[0]
        .lines
        .iter()
        .any(|l| l.kind == LineKind::NoNewline));

    assert_eq!(files[2].path, "docs/new_name.txt");
    assert_eq!(files[2].old_path.as_deref(), Some("old_name.txt"));
    assert_eq!(files[2].status, FileStatus::Renamed);

    assert_eq!(files[3].path, "obsolete.py");
    assert_eq!(files[3].status, FileStatus::Deleted);
    assert_eq!(files[3].deletions, 2);

    assert_eq!(files[4].path, "assets/logo.png");
    assert!(files[4].is_binary);

    // Build and verify hierarchical directory tree
    let tree = build_directory_tree(&files);
    // Directories come before files: assets/, docs/, src/, then obsolete.py
    assert_eq!(tree.len(), 4);
    match &tree[2] {
        TreeNode::Directory {
            name,
            path,
            file_count,
            additions,
            deletions,
            children,
        } => {
            assert_eq!(name, "src");
            assert_eq!(path, "src");
            assert_eq!(*file_count, 2);
            assert_eq!(*additions, 5);
            assert_eq!(*deletions, 1);
            // Inside src/, api/ directory comes before added.rs
            assert!(matches!(children[0], TreeNode::Directory { ref name, .. } if name == "api"));
            assert!(matches!(children[1], TreeNode::File { ref name, .. } if name == "added.rs"));
        }
        other => panic!("expected src directory node, got {other:?}"),
    }

    let outline = format_tree_outline(&tree);
    assert!(outline.contains("src/ (2 files, +5 -1)"));
    assert!(outline.contains("handler.rs [modified +2 -1]"));
}
