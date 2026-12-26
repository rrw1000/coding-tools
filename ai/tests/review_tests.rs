use ai::swarm::build_agent_command_args;
use ai::swarm::git::{GitReviewInspector, ReviewContextInspector, ReviewGitContext, ReviewScope};
use ai::isolate::config::{
    default_config_path, BackendKind, Config, WorkdirAccess, DEFAULT_CONFIG_YAML,
};
use ai::isolate::credentials::{stage_agy_host_credentials_with_lookup, KeyringLookup};
use ai::isolate::image::{ISOLATE_COMMS_SERVER_SCRIPT, ISOLATE_NET_INIT_PATH};
use ai::isolate::runner::{
    build_invocation, HostContext, InvocationOverrides, RunOutput, COMMS_SOCKET_CONTAINER_DIR,
    COMMS_SOCKET_CONTAINER_PATH,
};
use ai::review::{
    build_first_review_invocation, build_review_prompt, effective_review_overrides,
    format_review_report, parse_review_status, run_review_loop, run_review_loop_with_log,
    ReviewOptions, ReviewPromptContext, ReviewStatus, ReviewVerdict,
};
use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "review-test-{prefix}-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_ctx(tmp: &Path, is_tty: bool) -> (HostContext, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let agy_bin = bin_dir.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho agy\n").unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
    env_vars.insert("TERM".to_string(), "xterm-256color".to_string());

    let ctx = HostContext {
        uid: 1000,
        gid: 1000,
        home: home.clone(),
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty,
        path_env: Some(bin_dir.into_os_string()),
        env_vars,
        host_non_private_ips: Vec::new(),
        kvm_gid: None,
    };
    (ctx, home, agy_bin)
}

struct StaticReviewInspector {
    ctx: ReviewGitContext,
}

impl ReviewContextInspector for StaticReviewInspector {
    fn inspect(&self, _cwd: &Path, _base_ref: Option<&str>) -> Result<ReviewGitContext> {
        Ok(self.ctx.clone())
    }
}

fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git must be installed to run git tests");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn parses_xml_and_yaml_review_status_blocks() {
    let xml = r#"
Inspecting src/lib.rs and tests...
<ai_review_status>
<done>true</done>
<verdict>request_changes</verdict>
<summary>
Found a potential panic on empty input.
</summary>
<findings>
- Major: src/lib.rs:42 unwraps an empty iterator.
</findings>
<next_steps>
</next_steps>
</ai_review_status>
"#;
    assert_eq!(
        parse_review_status(xml),
        Some(ReviewStatus {
            done: true,
            verdict: Some(ReviewVerdict::RequestChanges),
            summary: "Found a potential panic on empty input.".to_string(),
            findings: Some("- Major: src/lib.rs:42 unwraps an empty iterator.".to_string()),
            next_steps: None,
        })
    );

    let yaml_fenced = r#"
<ai_review_status>
```yaml
done: true
verdict: lgtm
summary: Clean implementation with good test coverage.
findings: No issues found.
```
</ai_review_status>
"#;
    assert_eq!(
        parse_review_status(yaml_fenced),
        Some(ReviewStatus {
            done: true,
            verdict: Some(ReviewVerdict::Approve),
            summary: "Clean implementation with good test coverage.".to_string(),
            findings: Some("No issues found.".to_string()),
            next_steps: None,
        })
    );

    assert_eq!(ReviewVerdict::parse("approve"), Some(ReviewVerdict::Approve));
    assert_eq!(ReviewVerdict::parse("COMMENT"), Some(ReviewVerdict::Comment));
    assert_eq!(
        ReviewVerdict::parse("request-changes"),
        Some(ReviewVerdict::RequestChanges)
    );
    assert_eq!(
        ReviewVerdict::parse("changes requested"),
        Some(ReviewVerdict::RequestChanges)
    );
    assert_eq!(ReviewVerdict::parse("unknown"), None);
    assert_eq!(parse_review_status("no structured block here"), None);
}

#[test]
fn review_container_enforces_readonly_workdir_for_docker_and_bwrap() {
    let tmp = TempDir::new("readonly-container");
    let (ctx, home, _agy_bin) = make_ctx(tmp.path(), true);
    let gemini_cfg = home.join(".gemini/config");
    fs::create_dir_all(&gemini_cfg).unwrap();
    fs::write(gemini_cfg.join("prefs.json"), "{}").unwrap();

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let inspector = StaticReviewInspector {
        ctx: ReviewGitContext {
            is_git_repo: true,
            scope: ReviewScope::WorkingTree,
            head: Some("deadbeef".to_string()),
            status_short: " M src/main.rs".to_string(),
            commits: String::new(),
            diff_stat: " src/main.rs | 4 ++--".to_string(),
            diff: "@@ -1 +1 @@\n-old\n+new".to_string(),
            untracked_files: Vec::new(),
        },
    };

    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let canonical_sock_dir = fs::canonicalize(&sock_dir).unwrap();

    // 1. Docker backend mounts CWD read-only (`:ro`), mounts comms socket dir at
    //    `/run/isolate-comms` (never mounting `/comms` directly), disables TTY, and reuses isolate.
    let opts = ReviewOptions {
        command: "agy".to_string(),
        model: None,
        name: "reviewer-1".to_string(),
        comms_socket_dir: sock_dir.clone(),
        focus: Some("check edge cases".to_string()),
        base_ref: None,
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    let docker_inv = build_first_review_invocation(&cfg, &opts, &ctx, &inspector).unwrap();
    assert_eq!(docker_inv.program, "docker");
    assert!(!docker_inv.args.contains(&"-t".to_string()));

    let ro_cwd_mount = format!("{}:{}:ro", ctx.cwd.display(), ctx.cwd.display());
    let rw_cwd_mount = format!("{}:{}", ctx.cwd.display(), ctx.cwd.display());
    let sock_mount = format!(
        "{}:{COMMS_SOCKET_CONTAINER_DIR}",
        canonical_sock_dir.display()
    );
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &ro_cwd_mount]));
    assert!(!docker_inv.args.windows(2).any(|w| w == ["-v", &rw_cwd_mount]));
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &sock_mount]));
    assert!(!docker_inv.args.iter().any(|a| a.ends_with(":/comms")));
    assert!(!docker_inv.args.windows(2).any(|w| w == ["--add-dir", "/comms"]));
    assert!(docker_inv.args.windows(2).any(|w| {
        w == [
            "-e",
            &format!("ISOLATE_COMMS_SOCKET={COMMS_SOCKET_CONTAINER_PATH}"),
        ]
    }));
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-e", "ISOLATE_AGENT_NAME=reviewer-1"]));

    let print_idx = docker_inv
        .args
        .iter()
        .position(|a| a == "--print")
        .expect("expected --print flag");
    let prompt = &docker_inv.args[print_idx + 1];
    assert!(prompt.contains("style, logic, and security"));
    assert!(prompt.contains("**Logic**"));
    assert!(prompt.contains("**Security**"));
    assert!(prompt.contains("**Style**"));
    assert!(prompt.contains("`reviewer-1`"));
    assert!(prompt.contains("comms announce"));
    assert!(prompt.contains(COMMS_SOCKET_CONTAINER_PATH));
    assert!(prompt.contains("Visual Web & Android Verification Tools"));
    assert!(prompt.contains("webcheck capture"));
    assert!(prompt.contains("android-emu start"));
    assert!(prompt.contains("check edge cases"));
    assert!(prompt.contains("uncommitted working tree changes"));
    assert!(prompt.contains("+new"));

    let mut non_tty_ctx = ctx.clone();
    non_tty_ctx.is_tty = false;
    let expected_args = build_agent_command_args("agy", prompt).unwrap();
    let isolate_inv = build_invocation(
        &cfg,
        "agy",
        &expected_args,
        &effective_review_overrides(&opts),
        &non_tty_ctx,
    )
    .unwrap();
    assert_eq!(docker_inv, isolate_inv);

    // 2. Bubblewrap backend forces `--ro-bind` for CWD and `--bind` for `/run/isolate-comms`.
    let bwrap_opts = ReviewOptions {
        command: "agy".to_string(),
        model: None,
        name: "reviewer-bwrap".to_string(),
        comms_socket_dir: sock_dir.clone(),
        focus: None,
        base_ref: None,
        max_iterations: 2,
        overrides: InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            ..InvocationOverrides::default()
        },
    };
    let bwrap_inv = build_first_review_invocation(&cfg, &bwrap_opts, &ctx, &inspector).unwrap();
    assert_eq!(bwrap_inv.program, "bwrap");
    let cwd_str = ctx.cwd.display().to_string();
    assert!(bwrap_inv
        .args
        .windows(3)
        .any(|w| w == ["--ro-bind", &cwd_str, &cwd_str]));
    assert!(!bwrap_inv
        .args
        .windows(3)
        .any(|w| w == ["--bind", &cwd_str, &cwd_str]));
    assert!(bwrap_inv.args.windows(3).any(|w| {
        w == [
            "--bind",
            &canonical_sock_dir.display().to_string(),
            COMMS_SOCKET_CONTAINER_DIR,
        ]
    }));
    assert!(!bwrap_inv.args.iter().any(|a| a == "/comms"));

    // 3. Rejects unsupported commands like `bash` via shared `validate_agent_command`.
    let bash_opts = ReviewOptions {
        command: "bash".to_string(),
        model: None,
        name: "reviewer-1".to_string(),
        comms_socket_dir: sock_dir,
        focus: None,
        base_ref: None,
        max_iterations: 2,
        overrides: InvocationOverrides::default(),
    };
    let err = build_first_review_invocation(&cfg, &bash_opts, &ctx, &inspector).unwrap_err();
    assert!(err.to_string().contains("bash"));
}

#[test]
fn git_review_inspector_handles_working_tree_latest_commit_base_ref_and_non_git() {
    let tmp = TempDir::new("git-inspector");
    let non_git = tmp.path().join("plain-dir");
    fs::create_dir_all(&non_git).unwrap();

    let inspector = GitReviewInspector;

    // 1. Non-git directory without `--base` falls back to `ReviewScope::Directory`.
    let plain = inspector.inspect(&non_git, None).unwrap();
    assert!(!plain.is_git_repo);
    assert_eq!(plain.scope, ReviewScope::Directory);

    // Non-git directory WITH `--base` returns an error.
    let err = inspector.inspect(&non_git, Some("main")).unwrap_err();
    assert!(err.to_string().contains("git repository"));

    // 2. Initialize a real git repo and create two commits.
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init"]);
    run_git(&repo, &["config", "user.name", "Test User"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);

    fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "initial commit"]);
    run_git(&repo, &["tag", "v1"]);

    fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "bump return value to 2"]);

    // Clean working tree -> reviews latest commit (`HEAD`).
    let latest = inspector.inspect(&repo, None).unwrap();
    assert!(latest.is_git_repo);
    assert!(matches!(latest.scope, ReviewScope::LatestCommit(_)));
    assert!(latest.commits.contains("bump return value to 2"));
    assert!(latest.diff.contains("-pub fn v() -> i32 { 1 }"));
    assert!(latest.diff.contains("+pub fn v() -> i32 { 2 }"));

    // Dirty working tree (modified + untracked) -> reviews uncommitted changes.
    fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 3 }\n").unwrap();
    fs::write(repo.join("extra.rs"), "pub fn extra() {}\n").unwrap();
    let dirty = inspector.inspect(&repo, None).unwrap();
    assert_eq!(dirty.scope, ReviewScope::WorkingTree);
    assert!(dirty.status_short.contains("lib.rs"));
    assert!(dirty.untracked_files.iter().any(|f| f == "extra.rs"));
    assert!(dirty.diff.contains("+pub fn v() -> i32 { 3 }"));

    // Explicit `--base v1` includes both committed and uncommitted changes since v1.
    let since_v1 = inspector.inspect(&repo, Some("v1")).unwrap();
    assert_eq!(since_v1.scope, ReviewScope::SinceBase("v1".to_string()));
    assert!(since_v1.commits.contains("bump return value to 2"));
    assert!(since_v1.diff.contains("-pub fn v() -> i32 { 1 }"));
    assert!(since_v1.diff.contains("+pub fn v() -> i32 { 3 }"));

    // Invalid `--base` ref errors cleanly.
    let bad_ref = inspector.inspect(&repo, Some("does-not-exist")).unwrap_err();
    assert!(bad_ref.to_string().contains("does-not-exist"));
}

#[test]
fn review_loop_streams_logs_handles_retries_and_formats_report() {
    let tmp = TempDir::new("review-loop");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let opts = ReviewOptions {
        command: "agy".to_string(),
        model: None,
        name: "sec-reviewer".to_string(),
        comms_socket_dir: tmp.path().join("comms-sock"),
        focus: Some("security and error handling".to_string()),
        base_ref: Some("main".to_string()),
        max_iterations: 4,
        overrides: InvocationOverrides::default(),
    };
    let inspector = StaticReviewInspector {
        ctx: ReviewGitContext {
            is_git_repo: true,
            scope: ReviewScope::SinceBase("main".to_string()),
            head: Some("abc1234".to_string()),
            status_short: String::new(),
            commits: "abc1234 feat: add parser".to_string(),
            diff_stat: " src/parser.rs | 25 +++++++++++++++++++++++++".to_string(),
            diff: "+pub fn parse() {}".to_string(),
            untracked_files: Vec::new(),
        },
    };

    let mut log_buf: Vec<u8> = Vec::new();
    let mut prompts = Vec::new();
    let mut call_num = 0usize;

    let result = run_review_loop_with_log(
        &cfg,
        &opts,
        &ctx,
        &inspector,
        &mut log_buf,
        |inv, on_line| {
            call_num += 1;
            let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
            prompts.push(inv.args[print_idx + 1].clone());

            let stdout = match call_num {
                1 => concat!(
                    "Scanning src/parser.rs...\n",
                    "<ai_review_status>\n",
                    "<done>false</done>\n",
                    "<verdict>comment</verdict>\n",
                    "<summary>Checked parser entry points</summary>\n",
                    "<findings>- Minor: src/parser.rs:10 lacks doc comment</findings>\n",
                    "<next_steps>Inspect error paths in src/parser.rs</next_steps>\n",
                    "</ai_review_status>\n",
                ),
                2 => concat!(
                    "Reviewed error paths, forgot verdict.\n",
                    "<ai_review_status>\n",
                    "<done>true</done>\n",
                    "<verdict></verdict>\n",
                    "<summary>Found missing bounds check</summary>\n",
                    "<findings>- Major: src/parser.rs:18 unchecked slice index</findings>\n",
                    "<next_steps></next_steps>\n",
                    "</ai_review_status>\n",
                ),
                3 => concat!(
                    "Finalizing verdict.\n",
                    "<ai_review_status>\n",
                    "<done>true</done>\n",
                    "<verdict>request_changes</verdict>\n",
                    "<summary>Parser needs bounds checking before merging.</summary>\n",
                    "<findings>- Major: src/parser.rs:18 unchecked slice index\n- Minor: src/parser.rs:10 lacks doc comment</findings>\n",
                    "<next_steps></next_steps>\n",
                    "</ai_review_status>\n",
                ),
                _ => panic!("unexpected iteration {call_num}"),
            };

            for line in stdout.lines() {
                on_line(line);
            }
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: stdout.to_string(),
            })
        },
    )
    .unwrap();

    assert_eq!(result.iterations_run, 3);
    assert_eq!(result.verdict, ReviewVerdict::RequestChanges);
    assert_eq!(result.summary, "Parser needs bounds checking before merging.");
    assert!(result.findings.contains("unchecked slice index"));

    // Context carried across iterations.
    assert!(prompts[1].contains("Checked parser entry points"));
    assert!(prompts[1].contains("Inspect error paths in src/parser.rs"));
    assert!(prompts[2].contains("<verdict> was missing or invalid"));

    // Streaming activity log omits `<ai_review_status>` XML tags while recording visible lines.
    let log_text = String::from_utf8(log_buf).unwrap();
    assert!(log_text.contains("[ai review] Starting code review"));
    assert!(log_text.contains("scope: changes since 'main'"));
    assert!(log_text.contains("[iter 1] Scanning src/parser.rs..."));
    assert!(!log_text.contains("[iter 1] <ai_review_status>"));
    assert!(log_text.contains("verdict: REQUEST CHANGES"));
    assert!(log_text.contains("status: complete"));

    let report = format_review_report(&result);
    assert!(report.contains("=== Code Review (3 iterations) ==="));
    assert!(report.contains("Target: changes since 'main'"));
    assert!(report.contains("Verdict: REQUEST CHANGES"));
    assert!(report.contains("Parser needs bounds checking before merging."));
    assert!(report.contains("unchecked slice index"));

    // Non-zero exit fails immediately.
    let fail_err = run_review_loop(&cfg, &opts, &ctx, &inspector, |_inv| {
        Ok(RunOutput {
            exit_code: Some(1),
            success: false,
            stdout: "runtime error".to_string(),
        })
    })
    .unwrap_err();
    assert!(fail_err.to_string().contains("failed on iteration 1"));

    // Exhausting max_iterations fails cleanly.
    let short_opts = ReviewOptions {
        max_iterations: 1,
        ..opts
    };
    let max_err = run_review_loop(&cfg, &short_opts, &ctx, &inspector, |_inv| {
        Ok(RunOutput {
            exit_code: Some(0),
            success: true,
            stdout: "no status block".to_string(),
        })
    })
    .unwrap_err();
    assert!(max_err.to_string().contains("did not complete within 1 iterations"));
}

#[test]
fn review_prompt_truncates_oversized_diffs_with_guidance() {
    let huge_diff = "a".repeat(30 * 1024);
    let git_ctx = ReviewGitContext {
        is_git_repo: true,
        scope: ReviewScope::WorkingTree,
        head: Some("1234567".to_string()),
        status_short: " M big.txt".to_string(),
        commits: String::new(),
        diff_stat: " big.txt | 1000 ++++".to_string(),
        diff: huge_diff,
        untracked_files: Vec::new(),
    };
    let prompt = build_review_prompt(&ReviewPromptContext {
        agent_name: "reviewer-1",
        focus: None,
        mcp_servers: &[],
        iteration: 1,
        max_iterations: 3,
        previous_summary: None,
        previous_findings: None,
        previous_next_steps: None,
        feedback_note: None,
        git_ctx: &git_ctx,
    });
    assert!(prompt.contains("... (truncated)"));
    assert!(prompt.contains("diff above was truncated"));
    assert!(prompt.len() < 32 * 1024);
}

#[test]
fn cli_review_e2e_dry_run_old_config_error_and_full_run() {
    let tmp = TempDir::new("cli-review-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let docker_log = tmp.path().join("docker.log");
    let report_file = tmp.path().join("out/review.md");
    let log_file = tmp.path().join("out/review.log");

    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(
        &project_file,
        format!(
            "name: rev-bot\ncwd: {}\ncommdir: {}\nprompt: check logging\n",
            repo.display(),
            comm_dir.display()
        ),
    )
    .unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    run_git(&repo, &["init"]);
    run_git(&repo, &["config", "user.name", "Test User"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("app.rs"), "fn main() {}\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);
    fs::write(repo.join("app.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();

    let comms_server_js = tmp.path().join("isolate-comms-server.js");
    fs::write(&comms_server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    if [ "$3" = "isolate" ]; then
        echo '[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}}}}]'
        exit 0
    fi
    echo '[{{"Id":"sha256:old","Config":{{"Labels":null}}}}]'
    exit 0
fi
if [ "$1" = "stop" ]; then
    exit 0
fi
if [ "$1" = "run" ]; then
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            host_comms=""
            host_sock=""
            prev=""
            for arg in "$@"; do
                if [ "$prev" = "-v" ]; then
                    case "$arg" in
                        *:/comms) host_comms="${{arg%:/comms}}" ;;
                        *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
                    esac
                fi
                prev="$arg"
            done
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    cat <<'EOF'
Inspecting app.rs changes...
<ai_review_status>
<done>true</done>
<verdict>approve</verdict>
<summary>Simple greeting output added cleanly.</summary>
<findings>No issues found.</findings>
<next_steps></next_steps>
</ai_review_status>
EOF
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
        server_js = comms_server_js.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    let mut perms = fs::metadata(&fake_docker).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_docker, perms).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. `--dry-run` loads cwd/commdir/name/prompt from the project YAML and prints the comms
    //    server + read-only CWD review docker command without running docker or creating `commdir`.
    let dry = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["review", "--dry-run", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!comm_dir.exists(), "--dry-run must not create missing commdir");
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    let canonical_repo = fs::canonicalize(&repo).unwrap();
    let (comms_part, rev_part) = dry_stdout
        .split_once("# Review agent 'rev-bot'")
        .expect("expected comms server + review agent sections");
    assert!(comms_part.contains(&format!(
        "-v {}:/comms",
        fs::canonicalize(tmp.path()).unwrap().join("comms").display()
    )));
    assert!(rev_part.contains(&format!(
        "-v {}:{}:ro",
        canonical_repo.display(),
        canonical_repo.display()
    )));
    assert!(!rev_part.contains(":/comms"));
    assert!(rev_part.contains(":/run/isolate-comms"));
    assert!(!rev_part.contains("--add-dir /comms"));
    assert!(rev_part.contains("/usr/local/bin/agy"));
    assert!(rev_part.contains(ISOLATE_NET_INIT_PATH));
    assert!(rev_part.contains("style, logic, and security"));
    assert!(rev_part.contains("ISOLATE_AGENT_NAME=rev-bot"));
    assert!(rev_part.contains("comms announce"));
    assert!(rev_part.contains("check logging"));
    assert!(!docker_log.exists());

    // 2. Full run creates `commdir`, executes review, prints formatted report, and saves `--output` & `--log-file`.
    let run_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "review",
            "--output",
            report_file.to_str().unwrap(),
            "--log-file",
            log_file.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(comm_dir.is_dir(), "review run should create missing commdir");
    let stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(stdout.contains("=== Code Review (1 iteration) ==="));
    assert!(stdout.contains("Target: uncommitted working tree changes"));
    assert!(stdout.contains("Verdict: APPROVE"));
    assert!(stdout.contains("Simple greeting output added cleanly."));
    assert!(stdout.contains("No issues found."));
    assert!(report_file.exists());
    assert!(fs::read_to_string(&report_file)
        .unwrap()
        .contains("Verdict: APPROVE"));
    assert!(log_file.exists());
    let log_content = fs::read_to_string(&log_file).unwrap();
    assert!(log_content.contains("name: rev-bot"));
    assert!(log_content.contains("[iter 1] Inspecting app.rs changes..."));

    // 3. Legacy config pointing at `ubuntu:26.04` triggers old-config hint without deleting it.
    let cfg_path = default_config_path(&home);
    let old_yaml = "backend: docker\ndocker:\n  image: ubuntu:26.04\ncommands:\n  agy:\n    bin: ~/.local/bin/agy\n";
    fs::write(&cfg_path, old_yaml).unwrap();
    let old_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["review", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!old_out.status.success());
    let old_stderr = String::from_utf8_lossy(&old_out.stderr);
    assert!(
        old_stderr.contains(ISOLATE_NET_INIT_PATH)
            && old_stderr.contains("old config file")
            && old_stderr.contains("delete it and try again"),
        "unexpected stderr: {old_stderr}"
    );
    assert!(cfg_path.exists());
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), old_yaml);

    // 4. Rejects `--max-iterations 0`, missing project arg, and invalid `--name`.
    let zero_iter = Command::new(bin)
        .env("HOME", &home)
        .args([
            "review",
            "--max-iterations",
            "0",
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!zero_iter.status.success());

    let bad_name = Command::new(bin)
        .env("HOME", &home)
        .args([
            "review",
            "--name",
            "bad/name",
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_name.status.success());

    let missing_proj = Command::new(bin)
        .env("HOME", &home)
        .args(["review"])
        .output()
        .unwrap();
    assert!(!missing_proj.status.success());
}

struct FakeKeyring(BTreeMap<(String, String), String>);

impl KeyringLookup for FakeKeyring {
    fn lookup(&self, service: &str, username: &str) -> Option<String> {
        self.0
            .get(&(service.to_string(), username.to_string()))
            .cloned()
    }
}

#[test]
fn stages_host_keyring_and_env_adc_credentials_for_agy_and_cleans_up_on_drop() {
    let tmp = TempDir::new("agy-creds");
    let (mut ctx, home, _agy_bin) = make_ctx(tmp.path(), false);
    let runtime_dir = tmp.path().join("xdg-runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    ctx.env_vars.insert(
        "XDG_RUNTIME_DIR".to_string(),
        runtime_dir.display().to_string(),
    );
    ctx.env_vars
        .insert("GEMINI_API_KEY".to_string(), "test-gemini-key".to_string());
    ctx.env_vars
        .insert("AGY_ADC_AUTH".to_string(), "true".to_string());

    let external_adc = tmp.path().join("svc-account.json");
    fs::write(&external_adc, r#"{"type":"authorized_user"}"#).unwrap();
    ctx.env_vars.insert(
        "GOOGLE_APPLICATION_CREDENTIALS".to_string(),
        external_adc.display().to_string(),
    );

    // Host has ~/.config/antigravity and ~/.config/gcloud ADC, but NO file-backed oauth token
    // (it lives in the host keyring instead).
    let agy_cfg_dir = home.join(".config/antigravity");
    fs::create_dir_all(&agy_cfg_dir).unwrap();
    fs::write(agy_cfg_dir.join("credential-user-scope"), "consumer\n").unwrap();
    let gcloud_dir = home.join(".config/gcloud");
    fs::create_dir_all(&gcloud_dir).unwrap();
    let gcloud_adc = gcloud_dir.join("application_default_credentials.json");
    fs::write(&gcloud_adc, r#"{"type":"authorized_user"}"#).unwrap();

    let mut map = BTreeMap::new();
    map.insert(
        ("gemini".to_string(), "antigravity".to_string()),
        r#"{"access_token":"tok-123"}"#.to_string(),
    );
    let keyring = FakeKeyring(map);

    let staged_host_path;
    {
        let staged = stage_agy_host_credentials_with_lookup(&ctx, &keyring).unwrap();
        assert!(staged.has_temp_files());
        let seeds = staged.seed_copies();
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            seeds[0].target,
            home.join(".gemini/antigravity-cli/antigravity-oauth-token")
        );
        assert!(seeds[0].restrict_mode);
        assert!(seeds[0].source.starts_with(&runtime_dir));
        assert_eq!(
            fs::metadata(&seeds[0].source).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(seeds[0].source.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::read_to_string(&seeds[0].source).unwrap(),
            r#"{"access_token":"tok-123"}"#
        );
        staged_host_path = seeds[0].source.clone();

        // Even with a minimal config that lists NO mounts and NO passthrough_env, `agy` receives
        // all host credentials (keyring token, ~/.config/antigravity, gcloud ADC, env vars, and
        // GOOGLE_APPLICATION_CREDENTIALS file).
        let minimal_cfg: Config = serde_yaml::from_str(
            r#"
backend: docker
commands:
  agy:
    bin: ~/.local/bin/agy
"#,
        )
        .unwrap();

        let inv = build_invocation(
            &minimal_cfg,
            "agy",
            &[],
            &InvocationOverrides {
                workdir_access: Some(WorkdirAccess::ReadOnly),
                extra_copies: seeds,
                ..InvocationOverrides::default()
            },
            &ctx,
        )
        .unwrap();

        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["-e", "GEMINI_API_KEY=test-gemini-key"]));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["-e", "AGY_ADC_AUTH=true"]));
        assert!(inv.args.windows(2).any(|w| {
            w == [
                "-e",
                &format!("GOOGLE_APPLICATION_CREDENTIALS={}", external_adc.display()),
            ]
        }));
        let adc_mount = format!(
            "{}:{}:ro",
            fs::canonicalize(&external_adc).unwrap().display(),
            external_adc.display()
        );
        assert!(inv.args.windows(2).any(|w| w == ["-v", &adc_mount]));

        let sh_idx = inv
            .args
            .iter()
            .position(|a| a == "/bin/sh")
            .expect("expected startup copy script");
        let script = &inv.args[sh_idx + 2];
        assert!(script.contains(&agy_cfg_dir.display().to_string()));
        assert!(script.contains(&gcloud_adc.display().to_string()));
        assert!(script.contains(&format!(
            "chmod 0600 {}",
            home.join(".gemini/antigravity-cli/antigravity-oauth-token")
                .display()
        )));
    }

    // RAII drop removes the staged secret file and its private staging directory.
    assert!(!staged_host_path.exists());
    assert!(!staged_host_path.parent().unwrap().exists());
}

#[test]
fn cli_review_transfers_keyring_credentials_from_host_via_secret_tool_and_cleans_up() {
    let tmp = TempDir::new("cli-review-keyring");
    let home = tmp.path().join("home");
    let runtime_dir = tmp.path().join("runtime");
    let repo = tmp.path().join("repo");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let captured_token_file = tmp.path().join("captured-token.txt");
    let captured_path_file = tmp.path().join("captured-staged-path.txt");

    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    run_git(&repo, &["init"]);
    run_git(&repo, &["config", "user.name", "Test User"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("lib.rs"), "pub fn a() {}\n").unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-m", "init"]);

    // Fake `secret-tool` simulating a host GNOME Keyring holding agy's OAuth token
    // under service="gemini", username="antigravity" (matching zalando/go-keyring in agy).
    let fake_secret_tool = fake_bin.join("secret-tool");
    fs::write(
        &fake_secret_tool,
        r#"#!/bin/sh
if [ "$1" = "lookup" ] && [ "$2" = "service" ] && [ "$3" = "gemini" ] && [ "$4" = "username" ] && [ "$5" = "antigravity" ]; then
    printf '{"access_token":"host-keyring-token"}'
    exit 0
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_secret_tool, fs::Permissions::from_mode(0o755)).unwrap();

    let comms_server_js = tmp.path().join("isolate-comms-server.js");
    fs::write(&comms_server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    // Fake `docker` that runs the real comms server, locates the staged
    // `-v <host_file>:/run/isolate-seed/...:ro` mount, and records its path and contents.
    let fake_docker = fake_bin.join("docker");
    fs::write(
        &fake_docker,
        format!(
            r#"#!/bin/sh
set -e
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}}}}]'
    exit 0
fi
if [ "$1" = "stop" ]; then
    exit 0
fi
if [ "$1" = "run" ]; then
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            host_comms=""
            host_sock=""
            prev=""
            for arg in "$@"; do
                if [ "$prev" = "-v" ]; then
                    case "$arg" in
                        *:/comms) host_comms="${{arg%:/comms}}" ;;
                        *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
                    esac
                fi
                prev="$arg"
            done
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *ai-agy-creds*:/run/isolate-seed/*:ro)
                    host_file="${{arg%%:*}}"
                    printf '%s' "$host_file" > {path_out}
                    cat "$host_file" > {tok_out}
                    ;;
            esac
        fi
        prev="$arg"
    done
    cat <<'EOF'
<ai_review_status>
<done>true</done>
<verdict>approve</verdict>
<summary>Looks good.</summary>
<findings>No issues found.</findings>
<next_steps></next_steps>
</ai_review_status>
EOF
    exit 0
fi
exit 1
"#,
            server_js = comms_server_js.display(),
            path_out = captured_path_file.display(),
            tok_out = captured_token_file.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    fs::write(
        &project_file,
        format!(
            "name: rev-1\ncwd: {}\ncommdir: {}\n",
            repo.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("PATH", &path_env)
        .args(["review", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Token was staged and mounted read-only into the container during `docker run`.
    assert_eq!(
        fs::read_to_string(&captured_token_file).unwrap(),
        r#"{"access_token":"host-keyring-token"}"#
    );
    // And the temporary staged file on the host was cleaned up after `ai review` exited.
    let staged_path = PathBuf::from(fs::read_to_string(&captured_path_file).unwrap());
    assert!(
        !staged_path.exists(),
        "staged credential file '{}' must be deleted after exit",
        staged_path.display()
    );
}
