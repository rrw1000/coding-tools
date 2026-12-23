use std::collections::{HashMap, HashSet};
use vdiff::deps::{
    analyze_dependencies, analyze_dependencies_with_sources, EdgeKind, SectionKind,
};
use vdiff::diff::parse_unified_diff;

#[test]
fn partitions_rust_and_standalone_files_into_disjoint_sections() {
    let raw = r#"diff --git a/src/auth.rs b/src/auth.rs
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/src/auth.rs
@@ -0,0 +1,6 @@
+pub struct SessionValidator {
+    pub secret: String,
+}
+pub fn verify_session_token(token: &str) -> bool {
+    !token.is_empty()
+}
diff --git a/src/server.rs b/src/server.rs
index 1111111..2222222
--- a/src/server.rs
+++ b/src/server.rs
@@ -1,4 +1,7 @@
+use crate::auth::{SessionValidator, verify_session_token};
+
 fn handle_request(token: &str) -> bool {
-    true
+    let _v = SessionValidator { secret: "k".into() };
+    verify_session_token(token)
 }
diff --git a/src/lib.rs b/src/lib.rs
index 3333333..4444444
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
+pub mod auth;
 pub mod server;
diff --git a/src/metrics.rs b/src/metrics.rs
new file mode 100644
index 0000000..5555555
--- /dev/null
+++ b/src/metrics.rs
@@ -0,0 +1,3 @@
+pub fn record_latency_ms(ms: u64) {
+    let _ = ms;
+}
diff --git a/README.md b/README.md
index 6666666..7777777
--- a/README.md
+++ b/README.md
@@ -1 +1,2 @@
 # Project
+Updated docs.
"#;

    let files = parse_unified_diff(raw);
    let analysis = analyze_dependencies(&files);

    assert_eq!(analysis.total_files, 5);
    assert_eq!(analysis.coupled_sections, 1);
    assert_eq!(analysis.standalone_sections, 2);
    assert_eq!(analysis.total_sections, 3);

    // Every changed file appears in strictly one disjoint section
    let mut seen = HashSet::new();
    for sec in &analysis.sections {
        for f in &sec.files {
            assert!(
                seen.insert(f.path.clone()),
                "file '{}' appeared in multiple sections!",
                f.path
            );
        }
    }
    assert_eq!(seen.len(), files.len());

    // Coupled group comes first and links src/lib.rs, src/server.rs, src/auth.rs
    let coupled = &analysis.sections[0];
    assert_eq!(coupled.kind, SectionKind::Coupled);
    let coupled_paths: HashSet<&str> = coupled.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        coupled_paths,
        HashSet::from(["src/auth.rs", "src/lib.rs", "src/server.rs"])
    );
    assert!(coupled
        .edges
        .iter()
        .any(|e| e.from == "src/server.rs" && e.to == "src/auth.rs" && e.kind == EdgeKind::Import));
    assert!(coupled
        .edges
        .iter()
        .any(|e| e.from == "src/server.rs" && e.to == "src/auth.rs" && e.kind == EdgeKind::Symbol));
    assert!(coupled
        .edges
        .iter()
        .any(|e| e.from == "src/lib.rs" && e.to == "src/auth.rs" && e.kind == EdgeKind::Module));

    // Remaining two sections are standalone (README.md and src/metrics.rs in alphabetical order)
    assert_eq!(analysis.sections[1].kind, SectionKind::Standalone);
    assert_eq!(analysis.sections[1].files[0].path, "README.md");
    assert_eq!(analysis.sections[2].kind, SectionKind::Standalone);
    assert_eq!(analysis.sections[2].files[0].path, "src/metrics.rs");
}

#[test]
fn detects_js_python_c_go_imports_and_full_source_enrichment() {
    let raw = r#"diff --git a/web/api.ts b/web/api.ts
new file mode 100644
--- /dev/null
+++ b/web/api.ts
@@ -0,0 +1,2 @@
+export function fetchDiffPayload() { return {}; }
diff --git a/web/app.ts b/web/app.ts
--- a/web/app.ts
+++ b/web/app.ts
@@ -20,2 +20,3 @@
 function boot() {
+  fetchDiffPayload();
 }
diff --git a/py/parser.py b/py/parser.py
new file mode 100644
--- /dev/null
+++ b/py/parser.py
@@ -0,0 +1,2 @@
+def parse_tokens(s):
+    return s.split()
diff --git a/py/cli.py b/py/cli.py
new file mode 100644
--- /dev/null
+++ b/py/cli.py
@@ -0,0 +1,3 @@
+from .parser import parse_tokens
+def run_cli():
+    return parse_tokens("a b")
diff --git a/native/math.h b/native/math.h
new file mode 100644
--- /dev/null
+++ b/native/math.h
@@ -0,0 +1 @@
+int fast_sum(int a, int b);
diff --git a/native/math.c b/native/math.c
new file mode 100644
--- /dev/null
+++ b/native/math.c
@@ -0,0 +1,2 @@
+#include "math.h"
+int fast_sum(int a, int b) { return a + b; }
"#;

    let files = parse_unified_diff(raw);
    let mut full_sources = HashMap::new();
    // Import in web/app.ts sits outside line 20 hunk
    full_sources.insert(
        "web/app.ts".to_string(),
        "import { fetchDiffPayload } from './api';\n".to_string(),
    );

    let analysis = analyze_dependencies_with_sources(&files, Some(&full_sources));

    // Should form 3 strictly disjoint coupled groups: (web), (py), (native)
    assert_eq!(analysis.total_sections, 3);
    assert_eq!(analysis.coupled_sections, 3);
    assert_eq!(analysis.standalone_sections, 0);

    let all_edges: Vec<_> = analysis
        .sections
        .iter()
        .flat_map(|s| s.edges.iter())
        .collect();
    assert!(all_edges
        .iter()
        .any(|e| e.from == "web/app.ts" && e.to == "web/api.ts" && e.kind == EdgeKind::Import));
    assert!(all_edges
        .iter()
        .any(|e| e.from == "py/cli.py" && e.to == "py/parser.py" && e.kind == EdgeKind::Import));
    assert!(all_edges
        .iter()
        .any(|e| e.from == "native/math.c" && e.to == "native/math.h" && e.kind == EdgeKind::Import));
}

#[test]
fn does_not_create_false_rust_edges_for_external_crates_to_lib_rs() {
    let raw = r#"diff --git a/vdiff/Cargo.toml b/vdiff/Cargo.toml
new file mode 100644
--- /dev/null
+++ b/vdiff/Cargo.toml
@@ -0,0 +1,3 @@
+[package]
+name = "vdiff"
+version = "0.1.0"
diff --git a/vdiff/src/lib.rs b/vdiff/src/lib.rs
new file mode 100644
--- /dev/null
+++ b/vdiff/src/lib.rs
@@ -0,0 +1,2 @@
+pub fn top_helper() -> usize { 1 }
diff --git a/vdiff/src/cli.rs b/vdiff/src/cli.rs
new file mode 100644
--- /dev/null
+++ b/vdiff/src/cli.rs
@@ -0,0 +1,5 @@
+use std::collections::HashMap;
+use serde::Serialize;
+use anyhow::Result;
+use clap::Parser;
+pub struct CliArgs { pub count: usize }
diff --git a/vdiff/tests/integration.rs b/vdiff/tests/integration.rs
new file mode 100644
--- /dev/null
+++ b/vdiff/tests/integration.rs
@@ -0,0 +1,4 @@
+use std::path::Path;
+use vdiff::top_helper;
+fn run_check() { let _ = top_helper(); }
"#;

    let files = parse_unified_diff(raw);
    let analysis = analyze_dependencies(&files);
    let all_edges: Vec<_> = analysis
        .sections
        .iter()
        .flat_map(|s| s.edges.iter())
        .collect();

    // cli.rs only imports external crates (std, serde, anyhow, clap) — must NOT link to lib.rs
    assert!(
        !all_edges
            .iter()
            .any(|e| e.from == "vdiff/src/cli.rs" && e.to == "vdiff/src/lib.rs"),
        "cli.rs must not get bogus external-crate edge to lib.rs, got: {all_edges:?}"
    );
    // cli.rs should remain standalone
    assert!(analysis
        .sections
        .iter()
        .any(|s| s.kind == SectionKind::Standalone && s.files[0].path == "vdiff/src/cli.rs"));

    // Local crate import `use vdiff::top_helper` in integration test SHOULD link to vdiff/src/lib.rs
    assert!(
        all_edges
            .iter()
            .any(|e| e.from == "vdiff/tests/integration.rs"
                && e.to == "vdiff/src/lib.rs"
                && e.kind == EdgeKind::Import),
        "local crate import should still link integration test to lib.rs"
    );
}

#[test]
fn ignores_noise_symbol_find_and_resets_go_import_block_between_sections() {
    let raw = r#"diff --git a/src/uf.rs b/src/uf.rs
new file mode 100644
--- /dev/null
+++ b/src/uf.rs
@@ -0,0 +1,4 @@
+pub struct UnionFind;
+impl UnionFind {
+    pub fn find(&mut self, x: usize) -> usize { x }
+}
diff --git a/src/parser.rs b/src/parser.rs
new file mode 100644
--- /dev/null
+++ b/src/parser.rs
@@ -0,0 +1,3 @@
+pub fn locate_marker(s: &str) -> Option<usize> {
+    s.find("marker")
+}
diff --git a/pkg/util/util.go b/pkg/util/util.go
new file mode 100644
--- /dev/null
+++ b/pkg/util/util.go
@@ -0,0 +1,2 @@
+package util
+func Helper() {}
diff --git a/cmd/main.go b/cmd/main.go
--- a/cmd/main.go
+++ b/cmd/main.go
@@ -10,2 +10,3 @@ func main() {
+    msg := "pkg/util"
+    _ = msg
 }
"#;

    let files = parse_unified_diff(raw);
    let mut full_sources = HashMap::new();
    // Full source ends with an unclosed `import (` (e.g. malformed/truncated) — must not bleed into hunks!
    full_sources.insert(
        "cmd/main.go".to_string(),
        "package main\nimport (\n\t\"fmt\"\n".to_string(),
    );

    let analysis = analyze_dependencies_with_sources(&files, Some(&full_sources));
    let all_edges: Vec<_> = analysis
        .sections
        .iter()
        .flat_map(|s| s.edges.iter())
        .collect();

    assert!(
        !all_edges
            .iter()
            .any(|e| e.from == "src/parser.rs" && e.to == "src/uf.rs"),
        "str::find must not falsely couple parser.rs to uf.rs"
    );
    assert!(
        !all_edges
            .iter()
            .any(|e| e.from == "cmd/main.go" && e.to == "pkg/util/util.go"),
        "unclosed Go import block in full source must not bleed into diff hunks"
    );
}
