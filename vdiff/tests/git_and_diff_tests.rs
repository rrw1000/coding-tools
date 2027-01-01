use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;
use vdiff::deps::analyze_dependencies_with_sources;
use vdiff::diff::{parse_unified_diff, FileStatus, LineKind};
use vdiff::git::{
    load_diff, load_head_sources, validate_single_ref, validate_target_expr, TargetKind,
    EMPTY_TREE_SHA, WORKING_TREE_TARGET,
};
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

#[test]
fn git_diff_disables_textconv_ignores_noprefix_and_handles_tricky_paths() {
    let repo = init_test_repo();
    let p = repo.path();

    // Configure potentially disruptive user git config + malicious textconv filter
    let sentinel = p.join("textconv-was-executed.txt");
    git(p, &["config", "diff.noprefix", "true"]);
    git(p, &["config", "diff.mnemonicPrefix", "true"]);
    git(
        p,
        &[
            "config",
            "diff.evil.textconv",
            &format!("sh -c 'echo pwned > \"{}\"'", sentinel.display()),
        ],
    );

    fs::write(p.join(".gitattributes"), "*.secret diff=evil\n").unwrap();
    fs::write(p.join("a.secret"), "v1\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial"]);

    // Modify secret file AND add a binary file whose path contains `" b/"`
    fs::write(p.join("a.secret"), "v2\n").unwrap();
    fs::create_dir_all(p.join("sub/dir b")).unwrap();
    fs::write(p.join("sub/dir b/bin.dat"), b"\x00\x01\x02\xffbinary").unwrap();
    fs::create_dir_all(p.join("my dir")).unwrap();
    fs::write(p.join("my dir/logo.bin"), b"\x00\x89PNG\r\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "add binary files with spaces and b/"]);

    let diff = load_diff(p, "HEAD", None).expect("load_diff should succeed");

    // textconv filter MUST NOT have executed
    assert!(
        !sentinel.exists(),
        "git diff must pass --no-textconv so repository textconv filters never execute"
    );

    // Paths must be parsed accurately despite diff.noprefix=true and " b/" inside path
    let paths: Vec<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
    assert!(
        paths.contains(&"sub/dir b/bin.dat"),
        "expected 'sub/dir b/bin.dat' in {paths:?}"
    );
    assert!(
        paths.contains(&"my dir/logo.bin"),
        "expected 'my dir/logo.bin' in {paths:?}"
    );
    assert!(paths.contains(&"a.secret"));
}

#[test]
fn parses_mixed_quoted_headers_and_saturates_extreme_hunk_line_numbers() {
    let raw = concat!(
        "diff --git a/sub/dir b/bin.dat b/sub/dir b/bin.dat\n",
        "new file mode 100644\n",
        "Binary files /dev/null and b/sub/dir b/bin.dat differ\n",
        "diff --git a/plain name.txt \"b/quoted\\tname.txt\"\n",
        "similarity index 100%\n",
        "diff --git \"a/quoted\\tfirst.txt\" b/second with spaces.txt\n",
        "similarity index 100%\n",
        "diff --git a/extreme.rs b/extreme.rs\n",
        "--- a/extreme.rs\n",
        "+++ b/extreme.rs\n",
        "@@ -18446744073709551615,2 +18446744073709551615,2 @@\n",
        " context\n",
        "-old\n",
        "+new\n",
    );

    let files = parse_unified_diff(raw);
    assert_eq!(files.len(), 4);
    assert_eq!(files[0].path, "sub/dir b/bin.dat");
    assert!(files[0].is_binary);

    assert_eq!(files[1].old_path.as_deref(), Some("plain name.txt"));
    assert_eq!(files[1].new_path.as_deref(), Some("quoted\tname.txt"));
    assert_eq!(files[1].path, "quoted\tname.txt");

    assert_eq!(files[2].old_path.as_deref(), Some("quoted\tfirst.txt"));
    assert_eq!(
        files[2].new_path.as_deref(),
        Some("second with spaces.txt")
    );

    assert_eq!(files[3].path, "extreme.rs");
    assert_eq!(files[3].hunks[0].lines.len(), 3);
}

#[test]
fn empty_range_has_zero_commits_and_unrelated_three_dot_avoids_false_merge_base_label() {
    let repo = init_test_repo();
    let p = repo.path();

    fs::write(p.join("a.txt"), "hello\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "main commit"]);

    // Empty range HEAD..HEAD should report 0 commits
    let empty_diff = load_diff(p, "HEAD..HEAD", None).expect("HEAD..HEAD diff");
    assert_eq!(empty_diff.metadata.commits.len(), 0);
    assert!(empty_diff.files.is_empty());

    // Create unrelated orphan branch
    git(p, &["checkout", "--orphan", "orphan"]);
    git(p, &["rm", "-rf", "."]);
    fs::write(p.join("b.txt"), "orphan\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "orphan commit"]);

    let unrelated = load_diff(p, "main...orphan", None).expect("unrelated three-dot diff");
    assert!(
        !unrelated.metadata.base_ref_label.starts_with("merge-base("),
        "unrelated history fallback must not falsely label base as merge-base: {}",
        unrelated.metadata.base_ref_label
    );
    assert_eq!(unrelated.metadata.base_ref_label, "main");
}

#[test]
fn load_head_sources_skips_oversized_files() {
    let repo = init_test_repo();
    let p = repo.path();

    fs::write(p.join("small.rs"), "pub fn ok() {}\n").unwrap();
    fs::write(p.join("large.rs"), "a".repeat(2048)).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "add small and large"]);

    let diff = load_diff(p, "HEAD", None).unwrap();
    let sources = vdiff::git::load_head_sources(p, &diff.metadata.head_sha, &diff.files, 512);
    assert!(sources.contains_key("small.rs"));
    assert!(!sources.contains_key("large.rs"));
}

#[test]
fn loads_lightweight_and_annotated_tags_for_base_and_head_commits() {
    let repo = init_test_repo();
    let p = repo.path();

    // Commit 1 (root) with two tags (lightweight + annotated)
    fs::write(p.join("a.txt"), "v1\n").unwrap();
    git(p, &["add", "a.txt"]);
    git(p, &["commit", "-m", "initial"]);
    git(p, &["tag", "v0.1.0"]);
    git(p, &["tag", "-a", "base-annotated", "-m", "Annotated base tag"]);
    let c1 = git(p, &["rev-parse", "HEAD"]);

    // Root commit: base is EMPTY_TREE_SHA so base_tags must be empty, head_tags has both tags sorted
    let root_diff = load_diff(p, &c1, None).expect("root commit diff");
    assert!(root_diff.metadata.base_tags.is_empty());
    assert_eq!(
        root_diff.metadata.head_tags,
        vec!["base-annotated".to_string(), "v0.1.0".to_string()]
    );

    // Commit 2 with two tags (lightweight + annotated)
    fs::write(p.join("a.txt"), "v2\n").unwrap();
    git(p, &["add", "a.txt"]);
    git(p, &["commit", "-m", "second"]);
    git(p, &["tag", "v0.2.0"]);
    git(p, &["tag", "-a", "release/0.2", "-m", "Release 0.2"]);

    let head_diff = load_diff(p, "HEAD", None).expect("second commit diff");
    assert_eq!(
        head_diff.metadata.base_tags,
        vec!["base-annotated".to_string(), "v0.1.0".to_string()]
    );
    assert_eq!(
        head_diff.metadata.head_tags,
        vec!["release/0.2".to_string(), "v0.2.0".to_string()]
    );

    // Commit 3 with no tags
    fs::write(p.join("a.txt"), "v3\n").unwrap();
    git(p, &["add", "a.txt"]);
    git(p, &["commit", "-m", "third"]);

    let untagged_head = load_diff(p, "HEAD", None).expect("third commit diff");
    assert_eq!(
        untagged_head.metadata.base_tags,
        vec!["release/0.2".to_string(), "v0.2.0".to_string()]
    );
    assert!(untagged_head.metadata.head_tags.is_empty());
    assert_eq!(untagged_head.metadata.head_refs, vec!["main".to_string()]);

    // Add a remote-tracking ref and verify branch + remote + tag ordering in refs
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(p, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    git(p, &["tag", "v0.3.0"]);
    let decorated_head = load_diff(p, "HEAD", None).expect("decorated head diff");
    assert_eq!(
        decorated_head.metadata.head_refs,
        vec![
            "main".to_string(),
            "origin/main".to_string(),
            "v0.3.0".to_string(),
        ]
    );
    assert_eq!(decorated_head.metadata.head_tags, vec!["v0.3.0".to_string()]);

    // Explicit tag-to-tag range
    let range_diff = load_diff(p, "v0.1.0..v0.2.0", None).expect("tag range diff");
    assert_eq!(
        range_diff.metadata.base_tags,
        vec!["base-annotated".to_string(), "v0.1.0".to_string()]
    );
    assert_eq!(
        range_diff.metadata.head_tags,
        vec!["release/0.2".to_string(), "v0.2.0".to_string()]
    );
    assert_eq!(
        range_diff.metadata.base_refs,
        vec!["base-annotated".to_string(), "v0.1.0".to_string()]
    );
    assert_eq!(
        range_diff.metadata.head_refs,
        vec!["release/0.2".to_string(), "v0.2.0".to_string()]
    );
}

#[test]
fn now_target_diffs_uncommitted_staged_unstaged_and_untracked_changes_against_head() {
    let repo = init_test_repo();
    let p = repo.path();

    // Commit 1 (base)
    fs::create_dir_all(p.join("src")).unwrap();
    fs::write(p.join(".gitignore"), "*.ignored\n").unwrap();
    fs::write(p.join("src/unstaged.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    fs::write(p.join("src/staged.rs"), "pub fn b() -> i32 { 1 }\n").unwrap();
    fs::write(p.join("src/both.rs"), "pub fn c() -> i32 { 1 }\n").unwrap();
    fs::write(p.join("src/deleted_unstaged.rs"), "pub fn d() {}\n").unwrap();
    fs::write(p.join("src/deleted_staged.rs"), "pub fn e() {}\n").unwrap();
    fs::write(p.join("src/cached_removed.rs"), "pub fn f() {}\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial commit"]);
    git(p, &["tag", "v1.0.0"]);
    let head_sha = git(p, &["rev-parse", "HEAD"]);

    // 1. Clean working tree -> empty diff, WorkingTree target kind
    let clean = load_diff(p, WORKING_TREE_TARGET, None).expect("clean NOW diff");
    assert_eq!(clean.metadata.target_kind, TargetKind::WorkingTree);
    assert_eq!(clean.metadata.target_input, "NOW");
    assert_eq!(clean.metadata.base_sha, head_sha);
    assert_eq!(clean.metadata.base_ref_label, "HEAD");
    assert_eq!(clean.metadata.head_sha, "NOW");
    assert_eq!(clean.metadata.head_short_sha, "NOW");
    assert_eq!(clean.metadata.head_ref_label, "NOW");
    assert_eq!(
        clean.metadata.base_refs,
        vec!["main".to_string(), "v1.0.0".to_string()]
    );
    assert_eq!(clean.metadata.base_tags, vec!["v1.0.0".to_string()]);
    assert!(clean.metadata.head_refs.is_empty());
    assert!(clean.metadata.head_tags.is_empty());
    assert!(clean.metadata.commits.is_empty());
    assert!(clean.files.is_empty());

    // 2. Make diverse uncommitted changes:
    // - unstaged modification
    fs::write(p.join("src/unstaged.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
    // - staged modification
    fs::write(p.join("src/staged.rs"), "pub fn b() -> i32 { 3 }\n").unwrap();
    git(p, &["add", "src/staged.rs"]);
    // - staged modification + further unstaged modification
    fs::write(p.join("src/both.rs"), "pub fn c() -> i32 { 10 }\n").unwrap();
    git(p, &["add", "src/both.rs"]);
    fs::write(p.join("src/both.rs"), "pub fn c() -> i32 { 20 }\n").unwrap();
    // - unstaged deletion
    fs::remove_file(p.join("src/deleted_unstaged.rs")).unwrap();
    // - staged deletion
    git(p, &["rm", "src/deleted_staged.rs"]);
    // - staged new file
    fs::write(p.join("src/added_staged.rs"), "pub fn staged_new() {}\n").unwrap();
    git(p, &["add", "src/added_staged.rs"]);
    // - git rm --cached (deleted from index, still on disk -> must appear once as deleted, not duplicated)
    git(p, &["rm", "--cached", "src/cached_removed.rs"]);
    // - untracked non-ignored text file (coupled to unstaged.rs for dependency enrichment test)
    fs::write(
        p.join("src/untracked.rs"),
        "use crate::unstaged::a;\npub fn call_a() -> i32 { a() }\n",
    )
    .unwrap();
    // - untracked empty file
    fs::write(p.join("empty_untracked.txt"), "").unwrap();
    // - untracked binary file
    fs::write(p.join("untracked_bin.dat"), b"\x00\x01\x02\xff").unwrap();
    // - ignored untracked file (must NOT appear)
    fs::write(p.join("secret.ignored"), "should not show up\n").unwrap();
    // - nested git repo directory (must be skipped cleanly without error)
    let nested = p.join("nested_repo");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-b", "main"]);
    fs::write(nested.join("inner.txt"), "nested\n").unwrap();

    let diff = load_diff(p, "NOW", None).expect("working tree NOW diff");
    assert_eq!(diff.metadata.target_kind, TargetKind::WorkingTree);
    assert_eq!(diff.metadata.base_sha, head_sha);
    assert_eq!(diff.metadata.head_sha, "NOW");
    assert_eq!(diff.metadata.head_short_sha, "NOW");
    assert!(diff.metadata.commits.is_empty());

    let by_path = |path: &str| diff.files.iter().find(|f| f.path == path);
    assert_eq!(by_path("src/unstaged.rs").unwrap().status, FileStatus::Modified);
    assert_eq!(by_path("src/staged.rs").unwrap().status, FileStatus::Modified);
    let both = by_path("src/both.rs").unwrap();
    assert_eq!(both.status, FileStatus::Modified);
    assert!(diff.raw_diff.contains("+pub fn c() -> i32 { 20 }"));
    assert!(!diff.raw_diff.contains("+pub fn c() -> i32 { 10 }"));
    assert_eq!(
        by_path("src/deleted_unstaged.rs").unwrap().status,
        FileStatus::Deleted
    );
    assert_eq!(
        by_path("src/deleted_staged.rs").unwrap().status,
        FileStatus::Deleted
    );
    assert_eq!(
        by_path("src/added_staged.rs").unwrap().status,
        FileStatus::Added
    );
    assert_eq!(
        diff.files
            .iter()
            .filter(|f| f.path == "src/cached_removed.rs")
            .count(),
        1,
        "git rm --cached path must not be duplicated"
    );
    assert_eq!(
        by_path("src/cached_removed.rs").unwrap().status,
        FileStatus::Deleted
    );
    assert_eq!(
        by_path("src/untracked.rs").unwrap().status,
        FileStatus::Added
    );
    assert_eq!(
        by_path("empty_untracked.txt").unwrap().status,
        FileStatus::Added
    );
    let bin = by_path("untracked_bin.dat").unwrap();
    assert_eq!(bin.status, FileStatus::Added);
    assert!(bin.is_binary);
    assert!(by_path("secret.ignored").is_none());

    // 3. load_head_sources for NOW reads working tree files (including untracked) & skips oversized/symlinks
    fs::write(p.join("oversized.rs"), "x".repeat(2048)).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("src/unstaged.rs", p.join("sym_link.rs")).unwrap();
    let diff2 = load_diff(p, "NOW", None).expect("NOW diff with oversized & symlink");
    let sources = load_head_sources(p, &diff2.metadata.head_sha, &diff2.files, 512);
    assert!(sources.contains_key("src/unstaged.rs"));
    assert!(sources.contains_key("src/untracked.rs"));
    assert!(!sources.contains_key("oversized.rs"));
    assert!(!sources.contains_key("src/deleted_unstaged.rs"));
    #[cfg(unix)]
    assert!(!sources.contains_key("sym_link.rs"));

    // Dependency analysis works with working-tree sources
    let deps = analyze_dependencies_with_sources(&diff2.files, Some(&sources));
    assert!(deps.total_sections >= 1);
}

#[test]
fn now_target_supports_explicit_base_and_unborn_head() {
    // 1. Unborn HEAD (fresh repository with zero commits)
    let unborn = init_test_repo();
    let up = unborn.path();
    fs::write(up.join("staged.txt"), "staged line\n").unwrap();
    git(up, &["add", "staged.txt"]);
    fs::write(up.join("untracked.txt"), "untracked line\n").unwrap();

    let unborn_diff = load_diff(up, "NOW", None).expect("unborn HEAD NOW diff");
    assert_eq!(unborn_diff.metadata.target_kind, TargetKind::WorkingTree);
    assert_eq!(unborn_diff.metadata.base_sha, EMPTY_TREE_SHA);
    assert!(unborn_diff.metadata.is_root_commit);
    assert_eq!(unborn_diff.metadata.head_sha, "NOW");
    assert_eq!(unborn_diff.files.len(), 2);
    assert!(unborn_diff.files.iter().any(|f| f.path == "staged.txt"));
    assert!(unborn_diff.files.iter().any(|f| f.path == "untracked.txt"));

    // 2. Explicit --base with NOW includes committed + uncommitted changes since base
    let repo = init_test_repo();
    let p = repo.path();
    fs::write(p.join("a.txt"), "v1\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "commit 1"]);
    let c1 = git(p, &["rev-parse", "HEAD"]);

    fs::write(p.join("b.txt"), "committed\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "commit 2"]);

    fs::write(p.join("a.txt"), "v2 uncommitted\n").unwrap();
    fs::write(p.join("c.txt"), "untracked\n").unwrap();

    let diff = load_diff(p, "NOW", Some(&c1)).expect("NOW with explicit --base");
    assert_eq!(diff.metadata.target_kind, TargetKind::WorkingTree);
    assert_eq!(diff.metadata.base_sha, c1);
    assert_eq!(diff.metadata.head_sha, "NOW");
    assert_eq!(diff.metadata.commits.len(), 1);
    assert_eq!(diff.metadata.commits[0].subject, "commit 2");
    assert!(diff.files.iter().any(|f| f.path == "a.txt"));
    assert!(diff.files.iter().any(|f| f.path == "b.txt"));
    assert!(diff.files.iter().any(|f| f.path == "c.txt"));
}
