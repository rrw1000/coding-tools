use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;
use vdiff::agent::{build_agent_args, parse_agent_output, run_coding_agent, AgentConfig};
use vdiff::cli::AgentKind;
use vdiff::deps::analyze_dependencies;
use vdiff::git::load_diff;

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git spawn");
    assert!(out.status.success(), "git {:?} failed", args);
}

fn create_sample_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    git(p, &["init", "-b", "main"]);
    fs::create_dir_all(p.join("src")).unwrap();
    fs::write(p.join("src/app.rs"), "pub fn run() -> i32 { 1 }\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "init"]);

    fs::write(p.join("src/app.rs"), "pub fn run() -> i32 { 42 }\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "update return value"]);
    dir
}

#[test]
fn builds_expected_cli_args_for_agy_and_pi() {
    let agy_args = build_agent_args(AgentKind::Agy, "review this");
    assert_eq!(agy_args, vec!["--output-format", "text", "--print", "review this"]);

    let pi_args = build_agent_args(AgentKind::Pi, "review this");
    assert_eq!(pi_args, vec!["--no-session", "--print", "review this"]);
}

#[test]
fn parses_json_fenced_stream_json_and_markdown_fallback() {
    let valid = HashSet::from(["src/app.rs", "src/lib.rs"]);

    // 1. Fenced JSON
    let fenced = "Here is my analysis:\n```json\n{\"overview\":\"Looks clean\",\"insights\":[{\"title\":\"Hardcoded value\",\"category\":\"maintainability\",\"severity\":\"medium\",\"explanation\":\"Consider making 42 configurable.\",\"file\":\"./src/app.rs\",\"line\":1}]}\n```";
    let report = parse_agent_output("agy", fenced, &valid);
    assert!(report.parsed_as_json);
    assert_eq!(report.overview, "Looks clean");
    assert_eq!(report.insights.len(), 1);
    assert_eq!(report.insights[0].file.as_deref(), Some("src/app.rs"));
    assert_eq!(report.insights[0].line, Some(1));

    // 2. NDJSON stream-json
    let ndjson = "{\"type\":\"status\",\"text\":\"\"}\n{\"type\":\"result\",\"result\":\"{\\\"overview\\\":\\\"Streamed ok\\\",\\\"insights\\\":[{\\\"title\\\":\\\"Check error\\\",\\\"category\\\":\\\"bug\\\",\\\"severity\\\":\\\"high\\\",\\\"explanation\\\":\\\"Missing guard\\\",\\\"file\\\":\\\"src/lib.rs\\\",\\\"line\\\":9}]}\"}\n";
    let stream_report = parse_agent_output("pi", ndjson, &valid);
    assert!(stream_report.parsed_as_json);
    assert_eq!(stream_report.overview, "Streamed ok");
    assert_eq!(stream_report.insights[0].severity, "high");
    assert_eq!(stream_report.insights[0].file.as_deref(), Some("src/lib.rs"));

    // 3. Markdown fallback
    let md = "Overall the change is small and safe.\n\n### Potential Risk\nDouble-check src/app.rs:1 for callers relying on return value 1.\n";
    let md_report = parse_agent_output("agy", md, &valid);
    assert!(!md_report.parsed_as_json);
    assert_eq!(md_report.insights.len(), 1);
    assert_eq!(md_report.insights[0].title, "Potential Risk");
    assert_eq!(md_report.insights[0].file.as_deref(), Some("src/app.rs"));
    assert_eq!(md_report.insights[0].line, Some(1));
}

#[tokio::test]
async fn executes_mock_agy_and_pi_scripts_end_to_end() {
    let repo = create_sample_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);

    // Create mock agy script that validates flags and prints JSON insights
    let script_dir = TempDir::new().unwrap();
    let mock_agy = script_dir.path().join("mock-agy.sh");
    fs::write(
        &mock_agy,
        r#"#!/bin/sh
if [ "$1" != "--output-format" ] || [ "$2" != "text" ] || [ "$3" != "--print" ]; then
  echo "unexpected args: $@" >&2
  exit 2
fi
cat <<'EOF'
{"overview":"Mock agy reviewed the commit.","insights":[{"title":"Magic constant introduced","category":"maintainability","severity":"low","explanation":"Replace 42 with a named constant.","file":"src/app.rs","line":1}]}
EOF
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = AgentConfig {
        kind: Some(AgentKind::Agy),
        bin_override: Some(mock_agy),
        timeout_secs: 30,
    };
    let report = run_coding_agent(&cfg, repo.path(), &diff, &deps)
        .await
        .expect("mock agy should succeed");
    assert!(report.parsed_as_json);
    assert_eq!(report.agent, "agy");
    assert_eq!(report.insights.len(), 1);
    assert_eq!(report.insights[0].file.as_deref(), Some("src/app.rs"));

    // Create mock pi script that verifies pi flags and returns markdown fallback
    let mock_pi = script_dir.path().join("mock-pi.sh");
    fs::write(
        &mock_pi,
        r#"#!/bin/sh
if [ "$1" != "--no-session" ] || [ "$2" != "--print" ]; then
  echo "unexpected pi args: $@" >&2
  exit 3
fi
echo "Summary from mock pi."
echo "- Check src/app.rs:1 return contract."
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let pi_cfg = AgentConfig {
        kind: Some(AgentKind::Pi),
        bin_override: Some(mock_pi),
        timeout_secs: 30,
    };
    let pi_report = run_coding_agent(&pi_cfg, repo.path(), &diff, &deps)
        .await
        .expect("mock pi should succeed");
    assert_eq!(pi_report.agent, "pi");
    assert!(!pi_report.parsed_as_json);
    assert_eq!(pi_report.insights[0].file.as_deref(), Some("src/app.rs"));
    assert_eq!(pi_report.insights[0].line, Some(1));
}
