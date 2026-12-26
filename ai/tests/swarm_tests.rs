use ai::swarm::coordinator::{
    parse_coordinator_status, parse_coordinator_status_detailed, run_coordinated_swarm_with_log,
    CoordinatedSwarmOptions, CoordinatorAction, CoordinatorStatus, CoordinatorStatusParse,
    CoordinatorWaitMode, LimitViolation, ManagedAgentState, StartAgentRequest, SwarmLimitEnforcer,
};
use ai::swarm::git::{
    ensure_git_repository, merge_swarm_branches, stage_and_commit, validate_branch_name,
    write_commit_message, BranchMergeMethod, GitWorktreeInspector, MergeResolutionResult,
    SwarmGitGuard, WorktreeInspector, WorktreeSnapshot, COMMIT_MSG_FILENAME,
};
use ai::swarm::{
    build_agent_command_args, build_first_invocation, effective_agent_overrides,
    parse_iteration_status, run_agent_composition_with_log, run_agent_loop,
    run_agent_loop_with_log, run_merge_agent_loop_with_log, validate_agent_command, AgentOptions,
    IterationStatus, MergeAgentOptions,
};
use ai::isolate::config::{
    default_config_path, ubuntu_image, BackendKind, Config, DEFAULT_CONFIG_YAML,
};
use ai::isolate::image::{ISOLATE_COMMS_CLI_SCRIPT, ISOLATE_COMMS_SERVER_SCRIPT};
use ai::isolate::runner::{
    build_invocation, HostContext, Invocation, InvocationOverrides, RunOutput,
    COMMS_SOCKET_CONTAINER_DIR, COMMS_SOCKET_CONTAINER_PATH,
};
use ai::project::{
    ResolvedAgentInstance, ResolvedCoordinator, ResolvedSwarmLimits, ResolvedSwarmRole,
    ResolvedSwarmSpec,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agent-test-{prefix}-{nanos}-{}",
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

fn init_git_repo(dir: &Path) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git must be installed for swarm tests");
        assert!(
            out.status.success(),
            "git {:?} failed in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(dir.join("README.md"), "# test repo\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "initial commit"]);
}

fn make_ctx(tmp: &Path, is_tty: bool) -> (HostContext, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let agy_bin = bin_dir.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho hi\n").unwrap();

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

struct SequenceInspector {
    snapshots: RefCell<Vec<WorktreeSnapshot>>,
    fallback: WorktreeSnapshot,
}

impl SequenceInspector {
    fn new(mut snapshots: Vec<WorktreeSnapshot>) -> Self {
        let fallback = snapshots.last().cloned().unwrap_or_default();
        snapshots.reverse();
        Self {
            snapshots: RefCell::new(snapshots),
            fallback,
        }
    }
}

impl WorktreeInspector for SequenceInspector {
    fn snapshot(&self, _cwd: &Path) -> WorktreeSnapshot {
        self.snapshots
            .borrow_mut()
            .pop()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

#[test]
fn validates_supported_agent_commands() {
    assert!(validate_agent_command("agy").is_ok());

    let bash_err = validate_agent_command("bash").unwrap_err();
    let bash_msg = bash_err.to_string();
    assert!(bash_msg.contains("bash"), "unexpected error: {bash_msg}");
    assert!(bash_msg.contains("agy"), "unexpected error: {bash_msg}");

    let other_err = validate_agent_command("sh").unwrap_err();
    assert!(other_err.to_string().contains("agy"));
}

#[test]
fn parses_xml_and_yaml_iteration_status_blocks() {
    let xml_output = r#"
I inspected the repository and implemented the requested change.
Here is an example of the tag earlier in prose:
<ai_agent_status>
<done>false</done>
<summary>stale example</summary>
</ai_agent_status>

Now here is the real final block:
<ai_agent_status>
<done>true</done>
<summary>
Added retry logic and unit tests.
</summary>
<next_steps>
</next_steps>
<commit_message>
feat: add retry logic for transient errors

Wrap network calls with bounded exponential backoff:
- max 3 attempts
- jittered delay
</commit_message>
</ai_agent_status>
"#;

    let parsed = parse_iteration_status(xml_output).unwrap();
    assert_eq!(
        parsed,
        IterationStatus {
            done: true,
            summary: "Added retry logic and unit tests.".to_string(),
            next_steps: None,
            commit_message: Some(
                "feat: add retry logic for transient errors\n\n\
                 Wrap network calls with bounded exponential backoff:\n\
                 - max 3 attempts\n\
                 - jittered delay"
                    .to_string()
            ),
        }
    );

    let yaml_output = r#"
Done working.
<ai_agent_status>
```yaml
done: false
summary: Implemented parser
next_steps: Add CLI integration tests
commit_message: ""
```
</ai_agent_status>
"#;
    let parsed_yaml = parse_iteration_status(yaml_output).unwrap();
    assert_eq!(
        parsed_yaml,
        IterationStatus {
            done: false,
            summary: "Implemented parser".to_string(),
            next_steps: Some("Add CLI integration tests".to_string()),
            commit_message: None,
        }
    );

    assert!(parse_iteration_status("no status tags here").is_none());
    assert!(parse_iteration_status(
        "<ai_agent_status><done>maybe</done><summary>x</summary></ai_agent_status>"
    )
    .is_none());
}

#[test]
fn agent_container_matches_isolate_container_for_docker_and_bwrap() {
    let tmp = TempDir::new("matches-isolate");
    let (ctx, home, _agy_bin) = make_ctx(tmp.path(), true);

    let gemini_config = home.join(".gemini/config");
    fs::create_dir_all(&gemini_config).unwrap();
    fs::write(gemini_config.join("settings.json"), "{}").unwrap();

    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let canonical_sock_dir = fs::canonicalize(&sock_dir).unwrap();

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "coder-1".to_string(),
        comms_socket_dir: Some(sock_dir.clone()),
        teammates: vec!["coder-2".to_string(), "reviewer".to_string()],
        git_coord: None,
        prompt: "add a greeting function".to_string(),
        max_iterations: 5,
        overrides: InvocationOverrides::default(),
    };
    let inspector = SequenceInspector::new(vec![WorktreeSnapshot::default()]);

    let agent_inv = build_first_invocation(&cfg, &opts, &ctx, &inspector).unwrap();

    // Must not pass -t even when host stdin/stdout is a TTY (so stdout can be captured cleanly).
    assert_eq!(agent_inv.program, "docker");
    assert!(!agent_inv.args.contains(&"-t".to_string()));
    let sock_mount = format!(
        "{}:{COMMS_SOCKET_CONTAINER_DIR}",
        canonical_sock_dir.display()
    );
    assert!(agent_inv.args.windows(2).any(|w| w == ["-v", &sock_mount]));
    // Agent containers must NOT mount `/comms` directly on the filesystem.
    assert!(!agent_inv.args.iter().any(|a| a.ends_with(":/comms")));
    assert!(!agent_inv.args.windows(2).any(|w| w == ["--add-dir", "/comms"]));
    assert!(agent_inv.args.windows(2).any(|w| {
        w == [
            "-e",
            &format!("ISOLATE_COMMS_SOCKET={COMMS_SOCKET_CONTAINER_PATH}"),
        ]
    }));
    assert!(agent_inv
        .args
        .windows(2)
        .any(|w| w == ["-e", "ISOLATE_AGENT_NAME=coder-1"]));

    // Extract the prompt passed to `--print` and verify `build_invocation` produces an
    // identical container invocation when given the same non-TTY context and args.
    let print_idx = agent_inv
        .args
        .iter()
        .position(|a| a == "--print")
        .expect("expected --print flag");
    let rendered_prompt = &agent_inv.args[print_idx + 1];
    assert!(rendered_prompt.contains("add a greeting function"));
    assert!(rendered_prompt.contains("Iteration 1 of 5"));
    assert!(rendered_prompt.contains("`coder-1`"));
    assert!(rendered_prompt.contains("coder-2, reviewer"));
    assert!(rendered_prompt.contains("comms announce"));
    assert!(rendered_prompt.contains("comms send"));
    assert!(rendered_prompt.contains(COMMS_SOCKET_CONTAINER_PATH));
    assert!(rendered_prompt.contains("Visual Web & Android Verification Tools"));
    assert!(rendered_prompt.contains("webcheck capture"));
    assert!(rendered_prompt.contains("android-emu start"));
    assert!(rendered_prompt.contains("<ai_agent_status>"));

    let expected_args = build_agent_command_args("agy", rendered_prompt).unwrap();
    let mut non_tty_ctx = ctx.clone();
    non_tty_ctx.is_tty = false;
    let isolate_inv = build_invocation(
        &cfg,
        "agy",
        &expected_args,
        &effective_agent_overrides(&opts),
        &non_tty_ctx,
    )
    .unwrap();
    assert_eq!(agent_inv, isolate_inv);

    // Same equivalence check for bwrap backend.
    let bwrap_opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "bwrap-agent".to_string(),
        comms_socket_dir: Some(sock_dir.clone()),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "check bwrap".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            ..InvocationOverrides::default()
        },
    };
    let bwrap_agent = build_first_invocation(&cfg, &bwrap_opts, &ctx, &inspector).unwrap();
    assert_eq!(bwrap_agent.program, "bwrap");
    assert!(bwrap_agent.args.windows(3).any(|w| {
        w == [
            "--bind",
            &canonical_sock_dir.display().to_string(),
            COMMS_SOCKET_CONTAINER_DIR,
        ]
    }));
    assert!(!bwrap_agent.args.iter().any(|a| a == "/comms"));
    let bwrap_print_idx = bwrap_agent
        .args
        .iter()
        .position(|a| a == "--print")
        .unwrap();
    let bwrap_prompt = &bwrap_agent.args[bwrap_print_idx + 1];
    let bwrap_args = build_agent_command_args("agy", bwrap_prompt).unwrap();
    let bwrap_isolate = build_invocation(
        &cfg,
        "agy",
        &bwrap_args,
        &effective_agent_overrides(&bwrap_opts),
        &non_tty_ctx,
    )
    .unwrap();
    assert_eq!(bwrap_agent, bwrap_isolate);

    // Rejects HOME directly as CWD, matching isolate's safety rule for agy.
    let home_ctx = ctx.clone().with_workdir(&home).unwrap();
    let err = build_first_invocation(&cfg, &opts, &home_ctx, &inspector).unwrap_err();
    assert!(err.to_string().contains("cannot use HOME"));

    // Rejects bash explicitly.
    let bash_opts = AgentOptions {
        command: "bash".to_string(),
        model: None,
        name: "coder-1".to_string(),
        comms_socket_dir: Some(sock_dir.clone()),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "echo hi".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    let bash_err = build_first_invocation(&cfg, &bash_opts, &ctx, &inspector).unwrap_err();
    assert!(bash_err.to_string().contains("bash"));

    // Rejects invalid agent names (path separators, whitespace, `..`).
    for bad_name in ["", "bad/name", "../escape", "two words"] {
        let bad_opts = AgentOptions {
            command: "agy".to_string(),
            model: None,
            name: bad_name.to_string(),
            comms_socket_dir: Some(sock_dir.clone()),
            teammates: Vec::new(),
            git_coord: None,
            prompt: "hi".to_string(),
            max_iterations: 3,
            overrides: InvocationOverrides::default(),
        };
        assert!(
            build_first_invocation(&cfg, &bad_opts, &ctx, &inspector).is_err(),
            "expected error for invalid agent name {bad_name:?}"
        );
    }

    // Rejects a regular file as comms_socket_dir.
    let file_sock = tmp.path().join("not-a-dir.txt");
    fs::write(&file_sock, "x").unwrap();
    let file_sock_opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "coder-1".to_string(),
        comms_socket_dir: Some(file_sock),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "hi".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    assert!(build_first_invocation(&cfg, &file_sock_opts, &ctx, &inspector)
        .unwrap_err()
        .to_string()
        .contains("not a directory"));
}

#[test]
fn iterates_autonomously_until_done_and_passes_context_between_iterations() {
    let tmp = TempDir::new("loop-multi");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "feature-agent".to_string(),
        comms_socket_dir: Some(tmp.path().join("comms-sock")),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "implement feature X with tests".to_string(),
        max_iterations: 5,
        overrides: InvocationOverrides {
            docker_image: Some(ubuntu_image("24.04").unwrap()),
            ..InvocationOverrides::default()
        },
    };

    let inspector = SequenceInspector::new(vec![
        // Initial snapshot (iteration 1)
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: String::new(),
            diff_stat: String::new(),
        },
        // Snapshot before iteration 2
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: " M src/lib.rs".to_string(),
            diff_stat: " src/lib.rs | 10 ++++++++++".to_string(),
        },
        // Snapshot before iteration 3
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: " M src/lib.rs\n?? tests/feature_x.rs".to_string(),
            diff_stat: " src/lib.rs | 10 ++++++++++".to_string(),
        },
        // Final snapshot after completion
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: " M src/lib.rs\n?? tests/feature_x.rs".to_string(),
            diff_stat: " src/lib.rs | 10 ++++++++++".to_string(),
        },
    ]);

    let mut seen_prompts = Vec::new();
    let mut call_num = 0usize;

    let result = run_agent_loop(&cfg, &opts, &ctx, &inspector, |inv| {
        call_num += 1;
        assert!(inv.args.contains(&"ubuntu:24.04".to_string()));
        let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
        seen_prompts.push(inv.args[print_idx + 1].clone());

        let stdout = match call_num {
            1 => r#"
Working on feature X...
<ai_agent_status>
<done>false</done>
<summary>Added core implementation in src/lib.rs</summary>
<next_steps>Write unit tests in tests/feature_x.rs</next_steps>
<commit_message></commit_message>
</ai_agent_status>
"#,
            2 => r#"
Added tests and everything passes, forgot commit message!
<ai_agent_status>
<done>true</done>
<summary>Added tests for feature X</summary>
<next_steps></next_steps>
<commit_message>   </commit_message>
</ai_agent_status>
"#,
            3 => r#"
Prepared final commit message.
<ai_agent_status>
<done>true</done>
<summary>Implemented feature X and added unit tests</summary>
<next_steps></next_steps>
<commit_message>feat: implement feature X with unit tests

Add feature X in src/lib.rs and cover edge cases in tests/feature_x.rs.
</commit_message>
</ai_agent_status>
"#,
            _ => panic!("unexpected extra iteration"),
        };

        Ok(RunOutput {
            exit_code: Some(0),
            success: true,
            stdout: stdout.to_string(),
        })
    })
    .unwrap();

    assert_eq!(result.iterations_run, 3);
    assert_eq!(result.history.len(), 3);
    assert!(!result.initially_dirty);
    assert!(!result.head_moved);
    assert_eq!(result.summary, "Implemented feature X and added unit tests");
    assert_eq!(
        result.commit_message,
        "feat: implement feature X with unit tests\n\nAdd feature X in src/lib.rs and cover edge cases in tests/feature_x.rs."
    );
    assert!(result.final_worktree.has_changes());

    // Iteration 1 sees clean worktree.
    assert!(seen_prompts[0].contains("Working tree is currently clean."));
    // Iteration 2 receives iteration 1's summary, next_steps, and updated git status.
    assert!(seen_prompts[1].contains("Added core implementation in src/lib.rs"));
    assert!(seen_prompts[1].contains("Write unit tests in tests/feature_x.rs"));
    assert!(seen_prompts[1].contains("M src/lib.rs"));
    // Iteration 3 receives orchestrator feedback about missing commit message.
    assert!(seen_prompts[2].contains("<commit_message> was empty"));
}

#[test]
fn retries_when_status_block_missing_and_fails_at_max_iterations_or_nonzero_exit() {
    let tmp = TempDir::new("loop-errors");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let inspector = SequenceInspector::new(vec![WorktreeSnapshot::default()]);

    // 1. Missing status block triggers retry with reminder, then succeeds on iteration 2.
    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "typo-fixer".to_string(),
        comms_socket_dir: Some(tmp.path().join("comms-sock")),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "fix typo".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    let mut attempts = 0;
    let mut second_prompt = String::new();
    let ok = run_agent_loop(&cfg, &opts, &ctx, &inspector, |inv| {
        attempts += 1;
        let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
        if attempts == 2 {
            second_prompt = inv.args[print_idx + 1].clone();
        }
        let stdout = if attempts == 1 {
            "I fixed the typo in README.md."
        } else {
            "<ai_agent_status><done>true</done><summary>Fixed typo</summary><commit_message>docs: fix typo in README</commit_message></ai_agent_status>"
        };
        Ok(RunOutput {
            exit_code: Some(0),
            success: true,
            stdout: stdout.to_string(),
        })
    })
    .unwrap();
    assert_eq!(ok.iterations_run, 2);
    assert!(second_prompt.contains("did not end with a valid <ai_agent_status> block"));

    // 2. Exceeding max_iterations returns a clear error.
    let max_opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "endless-agent".to_string(),
        comms_socket_dir: Some(tmp.path().join("comms-sock")),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "endless task".to_string(),
        max_iterations: 2,
        overrides: InvocationOverrides::default(),
    };
    let max_err = run_agent_loop(&cfg, &max_opts, &ctx, &inspector, |_| {
        Ok(RunOutput {
            exit_code: Some(0),
            success: true,
            stdout: "<ai_agent_status><done>false</done><summary>Still going</summary><next_steps>Keep trying</next_steps></ai_agent_status>".to_string(),
        })
    })
    .unwrap_err();
    assert!(max_err
        .to_string()
        .contains("did not complete the task within 2 iterations"));
    assert!(max_err.to_string().contains("Keep trying"));

    // 3. Non-zero container exit aborts immediately.
    let fail_err = run_agent_loop(&cfg, &max_opts, &ctx, &inspector, |_| {
        Ok(RunOutput {
            exit_code: Some(125),
            success: false,
            stdout: "docker error detail".to_string(),
        })
    })
    .unwrap_err();
    assert!(fail_err.to_string().contains("exit code 125"));
    assert!(fail_err.to_string().contains("docker error detail"));
}

#[test]
fn detects_head_movement_and_writes_commit_message_file() {
    let tmp = TempDir::new("git-msg");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let fake_git_dir = tmp.path().join("fake-git");
    fs::create_dir_all(&fake_git_dir).unwrap();
    let msg_path = write_commit_message(&fake_git_dir, "feat: hello\r\n\r\nbody\r\n").unwrap();
    assert_eq!(msg_path, fake_git_dir.join(COMMIT_MSG_FILENAME));
    assert_eq!(
        fs::read_to_string(&msg_path).unwrap(),
        "feat: hello\n\nbody\n"
    );

    let inspector = SequenceInspector::new(vec![
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(fake_git_dir.clone()),
            head: Some("1111111".to_string()),
            status_short: String::new(),
            diff_stat: String::new(),
        },
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(fake_git_dir),
            head: Some("2222222".to_string()),
            status_short: String::new(),
            diff_stat: String::new(),
        },
    ]);
    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "head-checker".to_string(),
        comms_socket_dir: Some(tmp.path().join("comms-sock")),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "do something".to_string(),
        max_iterations: 2,
        overrides: InvocationOverrides::default(),
    };
    let res = run_agent_loop(&cfg, &opts, &ctx, &inspector, |_| {
        Ok(RunOutput {
            exit_code: Some(0),
            success: true,
            stdout: "<ai_agent_status><done>true</done><summary>Done</summary><commit_message>chore: done</commit_message></ai_agent_status>".to_string(),
        })
    })
    .unwrap();
    assert!(res.head_moved);
}

#[test]
fn git_worktree_inspector_and_stage_and_commit_work_on_real_repo() {
    // Skip gracefully in minimal container environments without `git` installed.
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("real-git");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    fs::write(repo.join("hello.txt"), "initial\n").unwrap();
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "initial commit"]);

    let inspector = GitWorktreeInspector;
    let clean = inspector.snapshot(&repo);
    assert!(clean.is_git_repo);
    assert!(clean.head.is_some());
    assert!(!clean.has_changes());

    // Make a working tree change and verify snapshot detects it.
    fs::write(repo.join("hello.txt"), "updated\n").unwrap();
    fs::write(repo.join("extra.txt"), "new file\n").unwrap();
    let dirty = inspector.snapshot(&repo);
    assert!(dirty.has_changes());
    assert!(dirty.status_short.contains("hello.txt"));
    assert!(dirty.status_short.contains("extra.txt"));
    assert!(dirty.diff_stat.contains("hello.txt"));

    // Write commit message inside .git/ and verify it does not show up in git status.
    let msg_path = write_commit_message(
        dirty.git_dir.as_ref().unwrap(),
        "feat: update hello and add extra\n\nDetailed commit body.",
    )
    .unwrap();
    let dirty_after_msg = inspector.snapshot(&repo);
    assert!(!dirty_after_msg.status_short.contains(COMMIT_MSG_FILENAME));

    // Stage and commit with the saved message.
    stage_and_commit(&repo, &msg_path).unwrap();
    let after_commit = inspector.snapshot(&repo);
    assert!(!after_commit.has_changes());
    assert_ne!(after_commit.head, clean.head);
    let log_msg = run_git(&["log", "-1", "--pretty=%B"]);
    assert_eq!(
        log_msg.trim(),
        "feat: update hello and add extra\n\nDetailed commit body."
    );
}

#[test]
fn cli_swarm_e2e_dry_run_and_command_validation() {
    let tmp = TempDir::new("cli-swarm-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let host_gemini_cfg = home.join(".gemini/config");
    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&comm_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&host_gemini_cfg).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(host_gemini_cfg.join("prefs.yaml"), "foo: bar\n").unwrap();
    fs::write(
        &project_file,
        format!(
            "name: coder-1\ncwd: {}\ncommdir: {}\nprompt: add a README file\n",
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Using `bash` as the agent command errors out cleanly.
    let bash_out = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", tmp.path().to_str().unwrap(), "feature/e2e", "bash"])
        .output()
        .unwrap();
    assert!(!bash_out.status.success());
    let bash_stderr = String::from_utf8_lossy(&bash_out.stderr);
    assert!(
        bash_stderr.contains("bash") && bash_stderr.contains("agy"),
        "unexpected stderr: {bash_stderr}"
    );

    // 2. `ai swarm --dry-run <dir> <branch> agy` initializes default config, loads cwd/commdir/name/prompt
    //    from `<dir>/swarm.yaml`, and outputs the isolated Docker invocation with `/comms` mount.
    let dry_run = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", "--dry-run", tmp.path().to_str().unwrap(), "feature/e2e", "agy"])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    assert!(default_config_path(&home).exists());

    let stdout = String::from_utf8_lossy(&dry_run.stdout);
    let canonical_target = fs::canonicalize(&target_dir).unwrap();
    let canonical_comm = fs::canonicalize(&comm_dir).unwrap();
    let expected_git_mount = format!(
        "{0}/.git:{0}/.git",
        canonical_target.display()
    );
    let (comms_part, after_comms) = stdout
        .split_once("# Coordinator 'coordinator' [read-only]")
        .expect("expected comms server + coordinator sections");
    let (coord_part, agent_part) = after_comms
        .split_once("# Worker role 'coder-1'")
        .expect("expected worker role 'coder-1' section");
    assert!(comms_part.contains("# Swarm git repo:"));
    assert!(comms_part.contains("# Swarm limits:"));
    assert!(comms_part.contains("--network none"));
    assert!(comms_part.contains(&format!("-v {}:/comms", canonical_comm.display())));
    assert!(comms_part.contains(":/run/isolate-comms"));
    assert!(coord_part.contains("ISOLATE_AGENT_NAME=coordinator"));
    assert!(coord_part.contains("ISOLATE_SWARM_ROLE=coordinator"));
    assert!(coord_part.contains("Project Limits & Available Worker Roles"));
    assert!(coord_part.contains("programmatically enforced"));
    assert!(agent_part.contains(&expected_git_mount));
    assert!(!agent_part.contains(":/comms"));
    assert!(agent_part.contains(":/run/isolate-comms"));
    assert!(!agent_part.contains("--add-dir /comms"));
    assert!(agent_part.contains("ISOLATE_SWARM_BRANCH=swarm/"));
    assert!(agent_part.contains("GIT_AUTHOR_NAME=coder-1-1"));
    assert!(agent_part.contains("## Git Coordination"));
    assert!(agent_part.contains(&format!("--tmpfs '{}:rw,", home.display())));
    assert!(agent_part.contains(" isolate "));
    assert!(coord_part.contains("--output-format stream-json"));
    assert!(agent_part.contains("/usr/local/bin/agy"));
    assert!(agent_part.contains("--dangerously-skip-permissions"));
    assert!(agent_part.contains("--output-format stream-json"));
    assert!(agent_part.contains("--print"));
    assert!(agent_part.contains("ISOLATE_AGENT_NAME=coder-1-1"));
    assert!(agent_part.contains("ISOLATE_COMMS_SOCKET=/run/isolate-comms/comms.sock"));
    assert!(agent_part.contains("coder-1-1"));
    assert!(agent_part.contains("comms announce"));
    assert!(agent_part.contains("add a README file"));

    // 3. `--ubuntu` is rejected on `swarm` (moved to `build` / `rebuild`), while `--backend bwrap`
    //    and CLI prompt / `--name` overrides work.
    let ubuntu_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--ubuntu",
            "24.04",
            "--dry-run",
            tmp.path().to_str().unwrap(),
            "feature/e2e",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(!ubuntu_out.status.success());

    let bwrap_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--backend",
            "bwrap",
            "--name",
            "override-coder",
            "--dry-run",
            tmp.path().to_str().unwrap(),
            "feature/e2e",
            "agy",
            "fix bug",
        ])
        .output()
        .unwrap();
    assert!(
        bwrap_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bwrap_out.stderr)
    );
    let bwrap_stdout = String::from_utf8_lossy(&bwrap_out.stdout);
    let (bwrap_comms, bwrap_after_comms) = bwrap_stdout
        .split_once("# Coordinator 'coordinator' [read-only]")
        .expect("expected bwrap comms + coordinator sections");
    let (bwrap_coord, bwrap_agent) = bwrap_after_comms
        .split_once("# Worker role 'override-coder'")
        .expect("expected bwrap worker role section");
    assert!(bwrap_comms.contains("bwrap "));
    assert!(bwrap_comms.contains(&format!("--bind {} /comms", canonical_comm.display())));
    assert!(bwrap_coord.contains("bwrap "));
    assert!(bwrap_coord.contains("ISOLATE_SWARM_ROLE coordinator"));
    assert!(bwrap_agent.contains("bwrap "));
    assert!(bwrap_agent.contains(&format!(
        "--bind {0}/.git {0}/.git",
        canonical_target.display()
    )));
    assert!(bwrap_agent.contains("--setenv ISOLATE_SWARM_BRANCH swarm/"));
    assert!(!bwrap_agent.contains(" /comms"));
    assert!(bwrap_agent.contains(" /run/isolate-comms"));
    assert!(bwrap_agent.contains("/run/isolate-bin/agy"));
    assert!(bwrap_agent.contains("override-coder"));
    assert!(bwrap_agent.contains("fix bug"));

    // 4. Invalid `--max-iterations 0`, `--coordinator-max-iterations 0`, and blank prompt fail cleanly.
    let zero_iter = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--max-iterations",
            "0",
            tmp.path().to_str().unwrap(),
            "feature/e2e",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(!zero_iter.status.success());

    let zero_coord_iter = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--coordinator-max-iterations",
            "0",
            tmp.path().to_str().unwrap(),
            "feature/e2e",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(!zero_coord_iter.status.success());

    let empty_prompt = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", tmp.path().to_str().unwrap(), "feature/e2e", "agy", "   "])
        .output()
        .unwrap();
    assert!(!empty_prompt.status.success());

    let no_prompt_dir = tmp.path().join("no-prompt-dir");
    fs::create_dir_all(&no_prompt_dir).unwrap();
    let no_prompt_proj = no_prompt_dir.join("swarm.yaml");
    fs::write(
        &no_prompt_proj,
        format!("cwd: {}\ncommdir: {}\n", target_dir.display(), comm_dir.display()),
    )
    .unwrap();
    let missing_prompt = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", no_prompt_dir.to_str().unwrap(), "feature/e2e", "agy"])
        .output()
        .unwrap();
    assert!(!missing_prompt.status.success());
}

#[test]
fn cli_swarm_errors_when_isolate_image_is_missing_and_runs_when_present() {
    let tmp = TempDir::new("cli-swarm-image-check");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let state_file = tmp.path().join("image-exists");
    let docker_log = tmp.path().join("docker.log");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(
        &project_file,
        format!(
            "name: coder-1\ncwd: {}\ncommdir: {}\nprompt: do work\n",
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    // Stage the real comms server script so fake `docker` launches a real Unix-socket server!
    let comms_server_js = tmp.path().join("isolate-comms-server.js");
    fs::write(&comms_server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    let coord_turn_file = tmp.path().join("coord-turn");
    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    if [ -f {state} ] && [ "$3" = "isolate" ]; then
        echo '[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}}}}]'
        exit 0
    fi
    echo "Error response from daemon: No such image: $3" >&2
    exit 1
fi
if [ "$1" = "stop" ]; then
    exit 0
fi
if [ "$1" = "run" ]; then
    swarm_role=""
    host_comms=""
    host_sock=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *:/comms) host_comms="${{arg%:/comms}}" ;;
                *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
            esac
        elif [ "$prev" = "-e" ]; then
            case "$arg" in
                ISOLATE_SWARM_ROLE=*) swarm_role="${{arg#ISOLATE_SWARM_ROLE=}}" ;;
            esac
        fi
        prev="$arg"
    done
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    if [ "$swarm_role" = "coordinator" ]; then
        if [ ! -f {coord_turn} ]; then
            echo 1 > {coord_turn}
            cat <<'EOF'
Starting worker coder-1.
<ai_coordinator_status>
<done>false</done>
<summary>Started coder-1 worker</summary>
<actions>
- action: start
  role: coder-1
  name: coder-1
</actions>
<wait>all</wait>
<next_steps>Verify completion</next_steps>
</ai_coordinator_status>
EOF
        else
            cat <<'EOF'
All work finished.
<ai_coordinator_status>
<done>true</done>
<summary>Coordinator verified coder-1 completed</summary>
<actions>[]</actions>
</ai_coordinator_status>
EOF
        fi
        exit 0
    fi
    cat <<'EOF'
Finished the task.
<ai_agent_status>
<done>true</done>
<summary>Completed requested change</summary>
<next_steps></next_steps>
<commit_message>chore: complete change</commit_message>
</ai_agent_status>
EOF
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
        state = state_file.display(),
        server_js = comms_server_js.display(),
        coord_turn = coord_turn_file.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    let mut perms = fs::metadata(&fake_docker).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_docker, perms).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Missing `isolate` image fails cleanly and advises `ai build` without calling `docker run`.
    let missing_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/image-check",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(!missing_out.status.success());
    let stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        stderr.contains("isolate") && stderr.contains("ai build"),
        "unexpected stderr: {stderr}"
    );
    let log_text = fs::read_to_string(&docker_log).unwrap();
    assert!(log_text.contains("image inspect isolate"));
    assert!(!log_text.contains("run "));

    // 2. Once `isolate` image exists, `ai swarm` creates a missing `commdir` and proceeds to run.
    fs::write(&state_file, "present").unwrap();
    assert!(!comm_dir.exists());
    let ok_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/image-check",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(comm_dir.is_dir(), "expected missing commdir to be created on execution");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(ok_stdout.contains("=== Swarm Summary (coordinator 'coordinator', 2 turns, 1 worker) ==="));
    assert!(ok_stdout.contains("=== Swarm Git Merge (target: feature/image-check, created) ==="));
    assert_eq!(
        git_in(&target_dir, &["show", "feature/image-check:.swarm/swarm.yaml"]),
        fs::read_to_string(&project_file).unwrap()
    );
    let final_log = fs::read_to_string(&docker_log).unwrap();
    assert!(final_log.contains(" isolate "));
}

#[test]
fn cli_swarm_suggests_deleting_old_config_when_image_lacks_net_init() {
    let tmp = TempDir::new("cli-swarm-old-config");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let docker_log = tmp.path().join("docker.log");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&comm_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(
        &project_file,
        format!(
            "name: coder-1\ncwd: {}\ncommdir: {}\nprompt: do work\n",
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let cfg_path = home.join(".config/ai/isolate.yaml");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    let old_yaml = r#"backend: docker
docker:
  image: ubuntu:26.04
commands:
  agy:
    bin: ~/.local/bin/agy
"#;
    fs::write(&cfg_path, old_yaml).unwrap();

    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{{"Id":"sha256:ubuntu","Config":{{"Labels":null}}}}]'
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    let mut perms = fs::metadata(&fake_docker).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_docker, perms).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/old-config",
            "agy",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("/usr/local/sbin/isolate-net-init")
            && stderr.contains("old config file")
            && stderr.contains(&cfg_path.display().to_string())
            && stderr.contains("delete it and try again"),
        "unexpected stderr: {stderr}"
    );
    assert!(cfg_path.exists(), "ai must not delete the user's config file");
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), old_yaml);
    let log_text = fs::read_to_string(&docker_log).unwrap();
    assert!(log_text.contains("image inspect ubuntu:26.04"));
    assert!(!log_text.contains("run "));
}

#[test]
fn outputs_detailed_per_iteration_activity_log() {
    let tmp = TempDir::new("iter-log");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "logger-agent".to_string(),
        comms_socket_dir: Some(tmp.path().join("comms-sock")),
        teammates: Vec::new(),
        git_coord: None,
        prompt: "add core logic and verify tests".to_string(),
        max_iterations: 5,
        overrides: InvocationOverrides::default(),
    };

    let inspector = SequenceInspector::new(vec![
        // Initial clean snapshot
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: String::new(),
            diff_stat: String::new(),
        },
        // After iteration 1: modified src/lib.rs
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: " M src/lib.rs".to_string(),
            diff_stat: " src/lib.rs | 8 ++++++++\n 1 file changed, 8 insertions(+)".to_string(),
        },
        // After iteration 2: same working tree (verification only)
        WorktreeSnapshot {
            is_git_repo: true,
            git_dir: Some(ctx.cwd.join(".git")),
            head: Some("abc123".to_string()),
            status_short: " M src/lib.rs".to_string(),
            diff_stat: " src/lib.rs | 8 ++++++++\n 1 file changed, 8 insertions(+)".to_string(),
        },
    ]);

    let mut log_buf: Vec<u8> = Vec::new();
    let mut call_num = 0usize;

    let result = run_agent_loop_with_log(
        &cfg,
        &opts,
        &ctx,
        &inspector,
        &mut log_buf,
        |_inv, on_line| {
            call_num += 1;
            let stdout = match call_num {
                1 => concat!(
                    "Inspecting src/lib.rs...\n",
                    "Edited src/lib.rs to add core logic.\n",
                    "<ai_agent_status>\n",
                    "<done>false</done>\n",
                    "<summary>Added core logic in src/lib.rs</summary>\n",
                    "<next_steps>Run tests and verify edge cases</next_steps>\n",
                    "<commit_message></commit_message>\n",
                    "</ai_agent_status>\n",
                ),
                2 => concat!(
                    "Running unit tests...\n",
                    "All unit tests passed.\n",
                    "<ai_agent_status>\n",
                    "<done>true</done>\n",
                    "<summary>Verified tests pass with the new core logic</summary>\n",
                    "<next_steps></next_steps>\n",
                    "<commit_message>feat: add core logic\n\nImplement core logic in src/lib.rs.</commit_message>\n",
                    "</ai_agent_status>\n",
                ),
                _ => panic!("unexpected iteration"),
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

    assert_eq!(result.iterations_run, 2);

    let log_text = String::from_utf8(log_buf).unwrap();
    assert!(log_text.contains("[ai swarm] Starting autonomous run"));
    assert!(log_text.contains("command: agy"));
    assert!(log_text.contains("prompt: add core logic and verify tests"));

    // Iteration 1 entries
    assert!(log_text.contains("=== Iteration 1/5 ==="));
    assert!(log_text.contains("focus: Initial task execution"));
    assert!(log_text.contains("[iter 1] Inspecting src/lib.rs..."));
    assert!(log_text.contains("[iter 1] Edited src/lib.rs to add core logic."));
    assert!(!log_text.contains("[iter 1] <ai_agent_status>"));
    assert!(!log_text.contains("[iter 1] <done>false</done>"));
    assert!(log_text.contains("what the agent did: Added core logic in src/lib.rs"));
    assert!(log_text.contains("working tree changes:"));
    assert!(log_text.contains("M src/lib.rs"));
    assert!(log_text.contains("diff summary: 1 file changed, 8 insertions(+)"));
    assert!(log_text.contains("status: continuing"));
    assert!(log_text.contains("next steps: Run tests and verify edge cases"));

    // Iteration 2 entries
    assert!(log_text.contains("=== Iteration 2/5 ==="));
    assert!(log_text.contains("focus: Run tests and verify edge cases"));
    assert!(log_text.contains("[iter 2] Running unit tests..."));
    assert!(log_text.contains("[iter 2] All unit tests passed."));
    assert!(log_text.contains("what the agent did: Verified tests pass with the new core logic"));
    assert!(log_text.contains("working tree: no new changes detected in this iteration"));
    assert!(log_text.contains("status: complete"));
    assert!(log_text.contains("commit subject: feat: add core logic"));
}

#[test]
fn invocation_streams_stdout_lines_live_while_capturing_full_output() {
    let inv = Invocation {
        program: "/bin/sh".to_string(),
        args: vec![
            "-c".to_string(),
            "printf 'alpha\\nbeta\\ngamma\\n'".to_string(),
        ],
        create_dirs: Vec::new(),
    };

    let mut streamed = Vec::new();
    let out = inv
        .run_capturing_stdout_with_line_cb(|line| streamed.push(line.to_string()))
        .unwrap();

    assert!(out.success);
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(streamed, vec!["alpha", "beta", "gamma"]);
    assert_eq!(out.stdout, "alpha\nbeta\ngamma\n");
}

struct SyncWorktreeInspector(WorktreeSnapshot);

impl WorktreeInspector for SyncWorktreeInspector {
    fn snapshot(&self, _cwd: &Path) -> WorktreeSnapshot {
        self.0.clone()
    }
}

#[test]
fn runs_multi_agent_composition_concurrently_with_teammates_and_readonly_roles() {
    let tmp = TempDir::new("composition-concurrent");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let instances = vec![
        ResolvedAgentInstance {
            name: "coder-1".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "Implement part 1".to_string(),
            readonly: false,
            max_iterations: 3,
        },
        ResolvedAgentInstance {
            name: "coder-2".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "Implement part 2".to_string(),
            readonly: false,
            max_iterations: 3,
        },
        ResolvedAgentInstance {
            name: "reviewer".to_string(),
            role: "reviewer".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "Review changes".to_string(),
            readonly: true,
            max_iterations: 2,
        },
    ];

    let inspector = SyncWorktreeInspector(WorktreeSnapshot::default());
    let mut log_buf: Vec<u8> = Vec::new();
    let observed: Mutex<BTreeMap<String, (Vec<String>, String)>> = Mutex::new(BTreeMap::new());

    let outcomes = run_agent_composition_with_log(
        &cfg,
        &instances,
        &sock_dir,
        None,
        &InvocationOverrides::default(),
        &ctx,
        &inspector,
        &mut log_buf,
        |agent_name, inv, on_line| {
            let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
            let prompt = inv.args[print_idx + 1].clone();
            observed
                .lock()
                .unwrap()
                .insert(agent_name.to_string(), (inv.args.clone(), prompt));
            on_line(&format!("{agent_name} working..."));
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: format!(
                    "{agent_name} working...\n\
                     <ai_agent_status>\n\
                     <done>true</done>\n\
                     <summary>{agent_name} completed</summary>\n\
                     <commit_message>feat({agent_name}): done</commit_message>\n\
                     </ai_agent_status>\n"
                ),
            })
        },
    );

    assert_eq!(outcomes.len(), 3);
    for outcome in &outcomes {
        assert!(outcome.result.is_ok(), "agent {} failed", outcome.instance.name);
    }

    let seen = observed.lock().unwrap();
    let cwd_ro = format!("{}:{}:ro", ctx.cwd.display(), ctx.cwd.display());
    let cwd_rw = format!("{}:{}", ctx.cwd.display(), ctx.cwd.display());

    // Reviewer gets read-only CWD mount; coders get read-write CWD mount.
    assert!(seen["reviewer"].0.windows(2).any(|w| w == ["-v", &cwd_ro]));
    assert!(seen["coder-1"].0.windows(2).any(|w| w == ["-v", &cwd_rw]));
    assert!(seen["coder-2"].0.windows(2).any(|w| w == ["-v", &cwd_rw]));

    // Every agent gets its own ISOLATE_AGENT_NAME and knows its teammates.
    assert!(seen["coder-1"]
        .0
        .windows(2)
        .any(|w| w == ["-e", "ISOLATE_AGENT_NAME=coder-1"]));
    assert!(seen["coder-1"].1.contains("coder-2, reviewer"));
    assert!(seen["coder-2"].1.contains("coder-1, reviewer"));
    assert!(seen["reviewer"].1.contains("coder-1, coder-2"));

    let log_text = String::from_utf8(log_buf).unwrap();
    assert!(log_text.contains("[ai swarm:coder-1]"));
    assert!(log_text.contains("[ai swarm:coder-2]"));
    assert!(log_text.contains("[ai swarm:reviewer]"));
}

#[test]
fn cli_swarm_e2e_routes_comms_through_server_and_logs_to_commdir() {
    let tmp = TempDir::new("cli-composition-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("isolate-comms-server.js");
    let cli_js = tmp.path().join("comms-cli.js");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(&server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();
    fs::write(&cli_js, ISOLATE_COMMS_CLI_SCRIPT).unwrap();

    fs::write(
        &project_file,
        format!(
            r#"cwd: {}
commdir: {}
prompt: Build widget module
agents:
  - name: coder
    count: 2
    prompt: Implement and test widget code.
  - name: reviewer
    count: 1
    readonly: true
    prompt: Review coder output.
"#,
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    // Fake `docker` that runs the real comms server container, runs the coordinator to start
    // `coder-1`, `coder-2`, and `reviewer`, and has each agent container invoke the real `comms`
    // CLI over the mounted Unix domain socket AND make real git commits inside its worktree/branch!
    let coord_turn_file = tmp.path().join("coord-turn-comp");
    let fake_docker = fake_bin.join("docker");
    let script = format!(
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
    host_comms=""
    host_sock=""
    agent_name=""
    swarm_role=""
    swarm_branch=""
    author_name=""
    author_email=""
    workdir=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *:/comms) host_comms="${{arg%:/comms}}" ;;
                *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
            esac
        elif [ "$prev" = "-w" ]; then
            workdir="$arg"
        elif [ "$prev" = "-e" ]; then
            case "$arg" in
                ISOLATE_AGENT_NAME=*) agent_name="${{arg#ISOLATE_AGENT_NAME=}}" ;;
                ISOLATE_SWARM_ROLE=*) swarm_role="${{arg#ISOLATE_SWARM_ROLE=}}" ;;
                ISOLATE_SWARM_BRANCH=*) swarm_branch="${{arg#ISOLATE_SWARM_BRANCH=}}" ;;
                GIT_AUTHOR_NAME=*) author_name="${{arg#GIT_AUTHOR_NAME=}}" ;;
                GIT_AUTHOR_EMAIL=*) author_email="${{arg#GIT_AUTHOR_EMAIL=}}" ;;
            esac
        fi
        prev="$arg"
    done
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    # Agent container must NEVER receive a `/comms` bind mount.
    if [ -n "$host_comms" ]; then
        echo "ERROR: agent container unexpectedly received /comms mount" >&2
        exit 99
    fi
    if [ "$swarm_role" = "coordinator" ]; then
        if [ ! -f {coord_turn} ]; then
            echo 1 > {coord_turn}
            ISOLATE_COMMS_SOCKET="$host_sock/comms.sock" ISOLATE_AGENT_NAME="$agent_name" node {cli_js} announce "coordinating swarm" >/dev/null
            cat <<'EOF'
Launching coder-1, coder-2, and reviewer.
<ai_coordinator_status>
<done>false</done>
<summary>Started coder-1, coder-2, and reviewer</summary>
<actions>
- action: start
  role: coder
  name: coder-1
- action: start
  role: coder
  name: coder-2
- action: start
  role: reviewer
  name: reviewer
</actions>
<wait>all</wait>
<next_steps>Verify workers complete</next_steps>
</ai_coordinator_status>
EOF
        else
            cat <<'EOF'
All workers completed cleanly.
<ai_coordinator_status>
<done>true</done>
<summary>All 3 workers completed</summary>
<actions>[]</actions>
</ai_coordinator_status>
EOF
        fi
        exit 0
    fi
    # Writable agents commit to their dedicated swarm branch in their isolated worktree.
    if [ -n "$swarm_branch" ]; then
        printf 'work by %s\n' "$agent_name" > "$workdir/${{agent_name}}.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add "${{agent_name}}.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat($agent_name): add ${{agent_name}}.txt" >/dev/null
    else
        # Read-only agent verifies git history is readable.
        git -C "$workdir" rev-parse HEAD >/dev/null
    fi
    ISOLATE_COMMS_SOCKET="$host_sock/comms.sock" ISOLATE_AGENT_NAME="$agent_name" node {cli_js} announce "online as $agent_name" >/dev/null
    ISOLATE_COMMS_SOCKET="$host_sock/comms.sock" ISOLATE_AGENT_NAME="$agent_name" node {cli_js} send --to all "hello from $agent_name" >/dev/null
    cat <<EOF
Agent $agent_name finished.
<ai_agent_status>
<done>true</done>
<summary>$agent_name completed its role</summary>
<next_steps></next_steps>
<commit_message>feat: completed by $agent_name</commit_message>
</ai_agent_status>
EOF
    exit 0
fi
exit 1
"#,
        server_js = server_js.display(),
        cli_js = cli_js.display(),
        coord_turn = coord_turn_file.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    let log_file = tmp.path().join("composition.log");
    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            "--log-file",
            log_file.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
            "feature/comms-composition",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("=== Swarm Summary (coordinator 'coordinator', 2 turns, 3 workers) ==="));
    assert!(stdout.contains("=== Swarm Git Merge (target: feature/comms-composition, created) ==="));
    assert!(stdout.contains("'coder-1' (role 'coder') completed"));
    assert!(stdout.contains("'coder-2' (role 'coder') completed"));
    assert!(stdout.contains("'reviewer' (role 'reviewer') [read-only] completed"));
    assert!(stdout.contains("Cleaned up 2 temporary swarm branch(es)."));

    // `.swarm/swarm.yaml` was committed first onto `feature/comms-composition`, both writable
    // agents' work was merged into `feature/comms-composition`, temporary `swarm/*` branches and
    // worktrees were cleaned up, and the host repo's working tree was left clean/untouched.
    assert_eq!(
        git_in(&target_dir, &["show", "feature/comms-composition:.swarm/swarm.yaml"]),
        fs::read_to_string(&project_file).unwrap()
    );
    assert_eq!(
        git_in(&target_dir, &["show", "feature/comms-composition:coder-1.txt"]).trim(),
        "work by coder-1"
    );
    assert_eq!(
        git_in(&target_dir, &["show", "feature/comms-composition:coder-2.txt"]).trim(),
        "work by coder-2"
    );
    let branch_out = Command::new("git")
        .arg("-C")
        .arg(&target_dir)
        .args(["branch", "--list", "swarm/*"])
        .output()
        .unwrap();
    let branches = String::from_utf8_lossy(&branch_out.stdout);
    assert!(
        branches.trim().is_empty(),
        "expected temporary swarm branches to be cleaned up after merge, got:\n{branches}"
    );
    let wt_out = Command::new("git")
        .arg("-C")
        .arg(&target_dir)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let wt_list = String::from_utf8_lossy(&wt_out.stdout);
    assert_eq!(
        wt_list.matches("worktree ").count(),
        1,
        "expected temporary swarm worktrees to be cleaned up, got:\n{wt_list}"
    );
    assert!(!target_dir.join("coder-1.txt").exists());
    assert!(!target_dir.join("coder-2.txt").exists());
    assert!(
        !stdout.contains("[comms #"),
        "comms server console logs should go to stderr, not stdout:\n{stdout}"
    );

    // Every message sent by an agent is logged by the comms server to the console (`stderr`)
    // and also captured in `--log-file`.
    let log_file_text = fs::read_to_string(&log_file).unwrap();
    for expected_agent in ["coder-1", "coder-2", "reviewer"] {
        let announce_fragment =
            format!("{expected_agent} -> all (announce): online as {expected_agent}");
        let msg_fragment =
            format!("{expected_agent} -> all (message): hello from {expected_agent}");
        assert!(
            stderr.contains(&announce_fragment),
            "expected comms announce log '{announce_fragment}' on stderr, got:\n{stderr}"
        );
        assert!(
            stderr.contains(&msg_fragment),
            "expected comms message log '{msg_fragment}' on stderr, got:\n{stderr}"
        );
        assert!(
            log_file_text.contains(&announce_fragment) && log_file_text.contains(&msg_fragment),
            "expected comms logs for {expected_agent} in --log-file, got:\n{log_file_text}"
        );
    }

    // Coordinator announced + all 3 workers announced & sent a message => 7 entries in `comm_dir/comms.json` (no `.txt` files)!
    let entries: Vec<String> = fs::read_dir(&comm_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["comms.json".to_string()],
        "expected only comms.json in comm_dir, got: {entries:?}"
    );
    let comms_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(comm_dir.join("comms.json")).unwrap()).unwrap();
    let messages = comms_doc["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        7,
        "expected 7 comms messages in comms.json, got: {comms_doc}"
    );
    for expected_agent in ["coordinator", "coder-1", "coder-2", "reviewer"] {
        assert!(
            messages.iter().any(|m| m["from"] == expected_agent),
            "expected message from {expected_agent} in {comms_doc}"
        );
    }
}

#[test]
fn cli_swarm_errors_when_isolate_image_lacks_comms_label() {
    let tmp = TempDir::new("cli-swarm-outdated-comms");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(
        &project_file,
        format!(
            "name: coder-1\ncwd: {}\ncommdir: {}\nprompt: do work\n",
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    // Image has `ai.isolate.net_init` but lacks `ai.isolate.comms`.
    let fake_docker = fake_bin.join("docker");
    fs::write(
        &fake_docker,
        r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{"Id":"sha256:iso","Config":{"Labels":{"ai.isolate.net_init":"1"}}}]'
    exit 0
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/comms-label",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("communication server") && stderr.contains("ai rebuild"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_agent_runs_single_standalone_agent_in_directory_without_comms_server() {
    let tmp = TempDir::new("cli-single-agent");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let docker_log = tmp.path().join("docker.log");
    let log_file = tmp.path().join("agent.log");

    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");
    let canonical_target = fs::canonicalize(&target_dir).unwrap();

    // 1. Rejects unsupported `--command bash`, `--max-iterations 0`, and blank prompt.
    let bash_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--command",
            "bash",
            target_dir.to_str().unwrap(),
            "do work",
        ])
        .output()
        .unwrap();
    assert!(!bash_out.status.success());
    assert!(String::from_utf8_lossy(&bash_out.stderr).contains("bash"));

    let zero_iter = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--max-iterations",
            "0",
            target_dir.to_str().unwrap(),
            "do work",
        ])
        .output()
        .unwrap();
    assert!(!zero_iter.status.success());

    let blank_prompt = Command::new(bin)
        .env("HOME", &home)
        .args(["agent", target_dir.to_str().unwrap(), "   "])
        .output()
        .unwrap();
    assert!(!blank_prompt.status.success());

    // 2. `--dry-run` prints only the single container command (no comms server, no comms mounts/env/prompt).
    let dry_run = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--dry-run",
            target_dir.to_str().unwrap(),
            "add",
            "unit",
            "tests",
        ])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert!(!dry_stdout.contains("# Comms server"));
    assert!(!dry_stdout.contains("/usr/local/sbin/isolate-comms-server"));
    assert!(!dry_stdout.contains("/run/isolate-comms"));
    assert!(!dry_stdout.contains(":/comms"));
    assert!(!dry_stdout.contains("ISOLATE_COMMS_SOCKET"));
    assert!(!dry_stdout.contains("ISOLATE_AGENT_NAME"));
    assert!(!dry_stdout.contains("comms announce"));
    assert!(dry_stdout.contains(&format!(
        "-v {}:{}",
        canonical_target.display(),
        canonical_target.display()
    )));
    assert!(dry_stdout.contains("/usr/local/bin/agy"));
    assert!(dry_stdout.contains("add unit tests"));

    // 3. `--readonly` + `--backend bwrap` mounts DIR read-only via bwrap.
    let ro_dry = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--dry-run",
            "--readonly",
            "--backend",
            "bwrap",
            target_dir.to_str().unwrap(),
            "audit code",
        ])
        .output()
        .unwrap();
    assert!(
        ro_dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ro_dry.stderr)
    );
    let ro_stdout = String::from_utf8_lossy(&ro_dry.stdout);
    assert!(ro_stdout.contains("bwrap "));
    assert!(ro_stdout.contains(&format!(
        "--ro-bind {} {}",
        canonical_target.display(),
        canonical_target.display()
    )));
    assert!(!ro_stdout.contains(" /run/isolate-comms"));
    assert!(!ro_stdout.contains("ISOLATE_COMMS_SOCKET"));

    // 4. Full execution works against an image that has `ai.isolate.net_init` (no `ai.isolate.comms` required),
    //    never launches a comms server, logs with `[ai agent]` prefix, and completes cleanly.
    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1"}}}}}}]'
    exit 0
fi
if [ "$1" = "run" ]; then
    cat <<'EOF'
Inspecting workspace...
<ai_agent_status>
<done>true</done>
<summary>Added unit tests cleanly</summary>
<next_steps></next_steps>
<commit_message>test: add unit tests</commit_message>
</ai_agent_status>
EOF
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let run_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "agent",
            "--no-prompt",
            "--log-file",
            log_file.to_str().unwrap(),
            target_dir.to_str().unwrap(),
            "add unit tests",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(run_out.status.success(), "stderr: {stderr}");

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(stdout.contains("=== Agent Completed (1 iteration) ==="));
    assert!(stdout.contains("Added unit tests cleanly"));
    assert!(stdout.contains("test: add unit tests"));
    assert!(!stdout.contains("Comms log"));

    assert!(stderr.contains("[ai agent] Starting autonomous run"));
    assert!(stderr.contains("[ai agent]   [iter 1] Inspecting workspace..."));
    assert!(!stderr.contains("[ai swarm]"));

    let log_file_text = fs::read_to_string(&log_file).unwrap();
    assert!(log_file_text.contains("[ai agent] Starting autonomous run"));

    let docker_calls = fs::read_to_string(&docker_log).unwrap();
    assert!(!docker_calls.contains("isolate-comms-server"));
    assert!(!docker_calls.contains("/run/isolate-comms"));
}

#[test]
fn swarm_git_coordination_rejects_non_git_or_unborn_repo_and_manages_worktrees() {
    let tmp = TempDir::new("swarm-git-lifecycle");
    let home = tmp.path().join("home");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    // 1. Non-git directory is rejected by `ensure_git_repository` and `ai swarm`.
    let non_git = tmp.path().join("plain-dir");
    let comm_dir = tmp.path().join("comms");
    let project_dir = tmp.path().join("non-git-proj");
    fs::create_dir_all(&project_dir).unwrap();
    let project_file = project_dir.join("swarm.yaml");
    fs::create_dir_all(&non_git).unwrap();
    fs::write(
        &project_file,
        format!(
            "name: coder\ncwd: {}\ncommdir: {}\nprompt: work\n",
            non_git.display(),
            comm_dir.display()
        ),
    )
    .unwrap();
    assert!(ensure_git_repository(&non_git)
        .unwrap_err()
        .to_string()
        .contains("not inside a git repository"));

    let bin = env!("CARGO_BIN_EXE_ai");
    let cli_non_git = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", "--dry-run", project_dir.to_str().unwrap(), "feature/non-git"])
        .output()
        .unwrap();
    assert!(!cli_non_git.status.success());
    assert!(String::from_utf8_lossy(&cli_non_git.stderr).contains("not inside a git repository"));

    // 2. Unborn git repository (initialized, 0 commits) is rejected cleanly.
    let unborn = tmp.path().join("unborn-repo");
    fs::create_dir_all(&unborn).unwrap();
    let init = Command::new("git")
        .arg("-C")
        .arg(&unborn)
        .arg("init")
        .output()
        .unwrap();
    assert!(init.status.success());
    assert!(ensure_git_repository(&unborn)
        .unwrap_err()
        .to_string()
        .contains("has no commits yet"));

    let unborn_proj_dir = tmp.path().join("unborn-proj");
    fs::create_dir_all(&unborn_proj_dir).unwrap();
    let unborn_proj = unborn_proj_dir.join("swarm.yaml");
    fs::write(
        &unborn_proj,
        format!(
            "name: coder\ncwd: {}\ncommdir: {}\nprompt: work\n",
            unborn.display(),
            comm_dir.display()
        ),
    )
    .unwrap();
    let cli_unborn = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", "--dry-run", unborn_proj_dir.to_str().unwrap(), "feature/unborn"])
        .output()
        .unwrap();
    assert!(!cli_unborn.status.success());
    assert!(String::from_utf8_lossy(&cli_unborn.stderr).contains("has no commits yet"));

    // 3. Valid git repository: SwarmGitGuard creates isolated worktrees per writable agent,
    //    auto-commits leftover worktree edits, prunes empty branches, and removes temp worktrees.
    let repo = tmp.path().join("real-repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let repo_info = ensure_git_repository(&repo).unwrap();

    let instances = vec![
        ResolvedAgentInstance {
            name: "coder-1".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "part 1".to_string(),
            readonly: false,
            max_iterations: 2,
        },
        ResolvedAgentInstance {
            name: "coder-2".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "part 2".to_string(),
            readonly: false,
            max_iterations: 2,
        },
        ResolvedAgentInstance {
            name: "reviewer".to_string(),
            role: "reviewer".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "review".to_string(),
            readonly: true,
            max_iterations: 2,
        },
    ];

    let guard = SwarmGitGuard::create(repo_info, &instances).unwrap();
    let ws1 = guard.plan().workspace_for("coder-1").unwrap().clone();
    let ws2 = guard.plan().workspace_for("coder-2").unwrap().clone();
    let ws_rev = guard.plan().workspace_for("reviewer").unwrap().clone();

    assert!(ws1.workdir.is_dir() && ws1.branch.is_some());
    assert!(ws2.workdir.is_dir() && ws2.branch.is_some());
    assert_eq!(ws_rev.workdir, fs::canonicalize(&repo).unwrap());
    assert!(ws_rev.branch.is_none());

    // Leave an uncommitted file in `coder-1`'s worktree (should be auto-committed on finalize);
    // leave `coder-2` completely untouched (its empty branch should be deleted on finalize).
    fs::write(ws1.workdir.join("feature.txt"), "hello from coder-1\n").unwrap();

    let outcomes = guard.finalize(&[
        ("coder-1", Some("feat: add feature file")),
        ("coder-2", Some("unused")),
    ]);
    assert_eq!(outcomes.len(), 2);

    let o1 = outcomes.iter().find(|o| o.agent_name == "coder-1").unwrap();
    assert!(o1.kept);
    assert!(o1.auto_committed_worktree);
    assert_eq!(o1.commit_count, 1);
    assert!(o1.commits_oneline.contains("feat: add feature file"));

    let o2 = outcomes.iter().find(|o| o.agent_name == "coder-2").unwrap();
    assert!(!o2.kept);
    assert_eq!(o2.commit_count, 0);

    // Worktrees are removed; coder-1 branch exists; coder-2 empty branch was deleted.
    assert!(!ws1.workdir.exists());
    assert!(!ws2.workdir.exists());
    let branches = String::from_utf8(
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--list", "swarm/*"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(branches.contains(&o1.branch));
    assert!(!branches.contains(&o2.branch));
}

#[test]
fn validates_git_branch_names() {
    for good in [
        "main",
        "feature/widgets",
        "swarm/output-1",
        "release_v1.2.3",
        "a/b/c",
    ] {
        assert!(
            validate_branch_name(good).is_ok(),
            "expected valid branch name {good:?}"
        );
    }
    for bad in [
        "",
        "   ",
        " leading",
        "-dash",
        "@",
        "HEAD",
        "/leading-slash",
        "trailing-slash/",
        "double//slash",
        "bad..dots",
        "bad@{ref}",
        "has space",
        "tilde~1",
        "caret^2",
        "colon:ref",
        "glob*",
        "a/.hidden",
        "a/trailing.",
        "a/foo.lock",
    ] {
        assert!(
            validate_branch_name(bad).is_err(),
            "expected invalid branch name {bad:?}"
        );
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn merge_swarm_branches_creates_and_updates_target_branch_and_cleans_up() {
    let tmp = TempDir::new("swarm-merge-clean");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let instances = vec![
        ResolvedAgentInstance {
            name: "coder-1".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p1".to_string(),
            readonly: false,
            max_iterations: 2,
        },
        ResolvedAgentInstance {
            name: "coder-2".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p2".to_string(),
            readonly: false,
            max_iterations: 2,
        },
    ];

    // 1. Target branch does not exist yet -> created from base, both disjoint branches merged,
    //    temporary swarm/* branches deleted, host working tree untouched.
    let repo_info = ensure_git_repository(&repo).unwrap();
    let guard = SwarmGitGuard::create_with_target(
        repo_info.clone(),
        &instances,
        Some("feature/widgets".to_string()),
    )
    .unwrap();
    let ws1 = guard.plan().workspace_for("coder-1").unwrap().clone();
    let ws2 = guard.plan().workspace_for("coder-2").unwrap().clone();

    fs::write(ws1.workdir.join("one.txt"), "from coder-1\n").unwrap();
    fs::write(ws2.workdir.join("two.txt"), "from coder-2\n").unwrap();

    let outcomes = guard.finalize(&[
        ("coder-1", Some("feat: add one.txt")),
        ("coder-2", Some("feat: add two.txt")),
    ]);
    let kept: Vec<_> = outcomes.iter().filter(|o| o.kept).cloned().collect();
    assert_eq!(kept.len(), 2);

    let merge_res = merge_swarm_branches(&repo_info, "feature/widgets", &kept, |_ctx| {
        panic!("clean merge must not invoke conflict resolver")
    })
    .unwrap();
    assert!(merge_res.branch_created);
    assert_eq!(merge_res.target_branch, "feature/widgets");
    assert_eq!(merge_res.merged_branches.len(), 2);
    assert_eq!(merge_res.merged_branches[0].method, BranchMergeMethod::FastForward);
    assert_eq!(merge_res.merged_branches[1].method, BranchMergeMethod::GitMerge);
    assert_eq!(merge_res.deleted_swarm_branches.len(), 2);

    assert_eq!(
        git_in(&repo, &["show", "feature/widgets:one.txt"]).trim(),
        "from coder-1"
    );
    assert_eq!(
        git_in(&repo, &["show", "feature/widgets:two.txt"]).trim(),
        "from coder-2"
    );
    // Temporary swarm/* branches deleted and no leftover worktrees.
    assert!(git_in(&repo, &["branch", "--list", "swarm/*"]).trim().is_empty());
    assert_eq!(
        git_in(&repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
    // Host working tree (still on initial branch) is untouched.
    assert!(!repo.join("one.txt").exists());
    assert!(!repo.join("two.txt").exists());

    // 2. Target branch already exists (not checked out) -> updated cleanly with new commits.
    let single_instance = vec![instances[0].clone()];
    let repo_info2 = ensure_git_repository(&repo).unwrap();
    let guard2 = SwarmGitGuard::create(repo_info2.clone(), &single_instance).unwrap();
    let ws_next = guard2.plan().workspace_for("coder-1").unwrap().clone();
    fs::write(ws_next.workdir.join("three.txt"), "from run 2\n").unwrap();
    let outcomes2 = guard2.finalize(&[("coder-1", Some("feat: add three.txt"))]);
    let kept2: Vec<_> = outcomes2.iter().filter(|o| o.kept).cloned().collect();

    let merge_res2 = merge_swarm_branches(&repo_info2, "feature/widgets", &kept2, |_ctx| {
        panic!("clean merge into existing branch must not invoke conflict resolver")
    })
    .unwrap();
    assert!(!merge_res2.branch_created);
    assert_eq!(
        git_in(&repo, &["show", "feature/widgets:one.txt"]).trim(),
        "from coder-1"
    );
    assert_eq!(
        git_in(&repo, &["show", "feature/widgets:three.txt"]).trim(),
        "from run 2"
    );
    assert!(git_in(&repo, &["branch", "--list", "swarm/*"]).trim().is_empty());

    // 3. Target branch IS currently checked out in `repo`:
    //    3a. Dirty tracked working tree refuses safely and preserves swarm/* branch.
    let current_branch = git_in(&repo, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_string();
    let repo_info3 = ensure_git_repository(&repo).unwrap();
    let guard3 = SwarmGitGuard::create(repo_info3.clone(), &single_instance).unwrap();
    let ws3 = guard3.plan().workspace_for("coder-1").unwrap().clone();
    fs::write(ws3.workdir.join("four.txt"), "from run 3\n").unwrap();
    let outcomes3 = guard3.finalize(&[("coder-1", Some("feat: add four.txt"))]);
    let kept3: Vec<_> = outcomes3.iter().filter(|o| o.kept).cloned().collect();

    // Dirty a tracked file in host repo.
    fs::write(repo.join("README.md"), "# dirty host edit\n").unwrap();
    let dirty_err =
        merge_swarm_branches(&repo_info3, &current_branch, &kept3, |_| unreachable!())
            .unwrap_err();
    assert!(dirty_err.to_string().contains("uncommitted changes"));
    // Swarm branch was preserved!
    assert!(git_in(&repo, &["branch", "--list", "swarm/*"]).contains(&kept3[0].branch));

    //    3b. Clean tracked working tree (even with an untracked project.yaml!) fast-forwards cleanly!
    git_in(&repo, &["checkout", "--", "README.md"]);
    fs::write(repo.join("untracked-project.yaml"), "cwd: .\n").unwrap();
    let merge_res3 =
        merge_swarm_branches(&repo_info3, &current_branch, &kept3, |_| unreachable!()).unwrap();
    assert!(!merge_res3.branch_created);
    assert_eq!(fs::read_to_string(repo.join("four.txt")).unwrap(), "from run 3\n");
    assert!(repo.join("untracked-project.yaml").exists());
    assert!(git_in(&repo, &["branch", "--list", "swarm/*"]).trim().is_empty());
}

#[test]
fn merge_swarm_branches_handles_conflicts_and_aborts_safely_on_failure() {
    let tmp = TempDir::new("swarm-merge-conflict");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let instances = vec![
        ResolvedAgentInstance {
            name: "coder-1".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p1".to_string(),
            readonly: false,
            max_iterations: 2,
        },
        ResolvedAgentInstance {
            name: "coder-2".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p2".to_string(),
            readonly: false,
            max_iterations: 2,
        },
    ];

    let repo_info = ensure_git_repository(&repo).unwrap();
    let guard = SwarmGitGuard::create(repo_info.clone(), &instances).unwrap();
    let ws1 = guard.plan().workspace_for("coder-1").unwrap().clone();
    let ws2 = guard.plan().workspace_for("coder-2").unwrap().clone();

    // Both agents edit README.md with conflicting content.
    fs::write(ws1.workdir.join("README.md"), "# repo by coder-1\n").unwrap();
    fs::write(ws2.workdir.join("README.md"), "# repo by coder-2\n").unwrap();

    let outcomes = guard.finalize(&[
        ("coder-1", Some("docs: update README from coder-1")),
        ("coder-2", Some("docs: update README from coder-2")),
    ]);
    let kept: Vec<_> = outcomes.iter().filter(|o| o.kept).cloned().collect();
    assert_eq!(kept.len(), 2);

    // 1. If conflict resolver cheats by running `git merge --abort`, merge_swarm_branches rejects
    //    it, does NOT create the target branch, and preserves both swarm/* branches.
    let abort_err = merge_swarm_branches(&repo_info, "feature/aborted", &kept, |ctx| {
        assert_eq!(ctx.conflicted_files, vec!["README.md".to_string()]);
        git_in(&ctx.workdir, &["merge", "--abort"]);
        Ok(MergeResolutionResult {
            iterations_run: 1,
            summary: "aborted".to_string(),
        })
    })
    .unwrap_err();
    assert!(
        abort_err.to_string().contains("not merged into HEAD"),
        "unexpected error: {abort_err}"
    );
    assert!(git_in(&repo, &["branch", "--list", "feature/aborted"])
        .trim()
        .is_empty());
    let preserved = git_in(&repo, &["branch", "--list", "swarm/*"]);
    assert!(preserved.contains(&kept[0].branch) && preserved.contains(&kept[1].branch));

    // 2. When conflict resolver resolves README.md and commits, target branch is created and
    //    temporary swarm/* branches are cleaned up.
    let mut saw_conflict = false;
    let merge_res = merge_swarm_branches(&repo_info, "feature/resolved", &kept, |ctx| {
        saw_conflict = true;
        assert_eq!(ctx.target_branch, "feature/resolved");
        assert_eq!(ctx.agent_name, "coder-2");
        assert_eq!(ctx.conflicted_files, vec!["README.md".to_string()]);
        assert_eq!(ctx.already_merged.len(), 1);
        assert_eq!(ctx.already_merged[0].0, "coder-1");

        fs::write(
            ctx.workdir.join("README.md"),
            "# repo by coder-1 and coder-2\n",
        )
        .unwrap();
        git_in(&ctx.workdir, &["add", "README.md"]);
        git_in(
            &ctx.workdir,
            &["-c", "commit.gpgsign=false", "commit", "--no-edit"],
        );
        Ok(MergeResolutionResult {
            iterations_run: 1,
            summary: "Combined README edits from coder-1 and coder-2".to_string(),
        })
    })
    .unwrap();
    assert!(saw_conflict);
    assert!(merge_res.branch_created);
    assert_eq!(
        git_in(&repo, &["show", "feature/resolved:README.md"]).trim(),
        "# repo by coder-1 and coder-2"
    );
    assert!(matches!(
        &merge_res.merged_branches[1].method,
        BranchMergeMethod::AgentResolved {
            conflicted_files,
            iterations_run: 1,
            ..
        } if conflicted_files == &vec!["README.md".to_string()]
    ));
    assert!(git_in(&repo, &["branch", "--list", "swarm/*"]).trim().is_empty());
    assert_eq!(
        git_in(&repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn merge_agent_loop_retries_until_conflicts_are_resolved_and_committed() {
    let tmp = TempDir::new("merge-agent-loop");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let instances = vec![
        ResolvedAgentInstance {
            name: "coder-1".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p1".to_string(),
            readonly: false,
            max_iterations: 2,
        },
        ResolvedAgentInstance {
            name: "coder-2".to_string(),
            role: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "p2".to_string(),
            readonly: false,
            max_iterations: 2,
        },
    ];
    let repo_info = ensure_git_repository(&repo).unwrap();
    let guard = SwarmGitGuard::create(repo_info.clone(), &instances).unwrap();
    let ws1 = guard.plan().workspace_for("coder-1").unwrap().clone();
    let ws2 = guard.plan().workspace_for("coder-2").unwrap().clone();
    fs::write(ws1.workdir.join("README.md"), "line from coder-1\n").unwrap();
    fs::write(ws2.workdir.join("README.md"), "line from coder-2\n").unwrap();
    let outcomes = guard.finalize(&[
        ("coder-1", Some("feat: coder-1 README")),
        ("coder-2", Some("feat: coder-2 README")),
    ]);
    let kept: Vec<_> = outcomes.iter().filter(|o| o.kept).cloned().collect();

    let mut seen_prompts = Vec::new();
    let mut log_buf = Vec::new();
    let inspector = GitWorktreeInspector;

    let merge_res = merge_swarm_branches(&repo_info, "feature/agent-loop", &kept, |conflict| {
        let merge_opts = MergeAgentOptions {
            command: "agy".to_string(),
            model: None,
            conflict: conflict.clone(),
            max_iterations: 4,
            overrides: InvocationOverrides::default(),
        };
        let mut iter_count = 0usize;
        run_merge_agent_loop_with_log(
            &cfg,
            &merge_opts,
            &ctx,
            &inspector,
            &mut log_buf,
            |inv, _on_line| {
                iter_count += 1;
                let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
                seen_prompts.push(inv.args[print_idx + 1].clone());

                match iter_count {
                    1 => {
                        // Prematurely claims done while README.md is still conflicted.
                    }
                    2 => {
                        // Resolves and stages README.md, but forgets to run `git commit`.
                        fs::write(
                            conflict.workdir.join("README.md"),
                            "line from coder-1 + coder-2\n",
                        )
                        .unwrap();
                        git_in(&conflict.workdir, &["add", "README.md"]);
                    }
                    3 => {
                        // Completes the merge commit!
                        git_in(
                            &conflict.workdir,
                            &["-c", "commit.gpgsign=false", "commit", "--no-edit"],
                        );
                    }
                    _ => panic!("unexpected extra merge iteration"),
                }

                Ok(RunOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout: format!(
                        "Merge attempt {iter_count}\n\
                         <ai_agent_status>\n\
                         <done>true</done>\n\
                         <summary>Resolved conflict on attempt {iter_count}</summary>\n\
                         <next_steps></next_steps>\n\
                         <commit_message></commit_message>\n\
                         </ai_agent_status>\n"
                    ),
                })
            },
        )
    })
    .unwrap();

    assert_eq!(seen_prompts.len(), 3);
    assert!(seen_prompts[0].contains("feature/agent-loop"));
    assert!(seen_prompts[0].contains("`README.md`"));
    assert!(seen_prompts[1].contains("Unresolved merge conflicts remain"));
    assert!(seen_prompts[2].contains("MERGE_HEAD"));

    assert_eq!(
        git_in(&repo, &["show", "feature/agent-loop:README.md"]).trim(),
        "line from coder-1 + coder-2"
    );
    assert!(matches!(
        &merge_res.merged_branches[1].method,
        BranchMergeMethod::AgentResolved {
            iterations_run: 3,
            ..
        }
    ));
}

#[test]
fn cli_swarm_merges_into_configured_branch_and_resolves_conflicts_via_agent() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("cli-swarm-merge-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let scripts_dir = tmp.path().join("comms-scripts");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::create_dir_all(&scripts_dir).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let server_js = scripts_dir.join("server.js");
    let cli_js = scripts_dir.join("cli.js");
    fs::write(&server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();
    fs::write(&cli_js, ISOLATE_COMMS_CLI_SCRIPT).unwrap();

    fs::write(
        &project_file,
        format!(
            r#"cwd: {}
commdir: {}
branch: feature/widgets
prompt: Build widget module
agents:
  - name: coder
    count: 2
    prompt: Implement and test widget code.
  - name: reviewer
    count: 1
    readonly: true
    prompt: Review coder output.
"#,
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. `--dry-run` shows the CLI target branch and `.swarm/swarm.yaml` commit plan.
    let dry = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--dry-run",
            tmp.path().to_str().unwrap(),
            "feature/widgets",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success(), "stderr: {}", String::from_utf8_lossy(&dry.stderr));
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_stdout.contains("target branch: feature/widgets"));
    assert!(dry_stdout.contains(".swarm/swarm.yaml on branch 'feature/widgets'"));
    assert!(dry_stdout.contains("ISOLATE_SWARM_TARGET_BRANCH=feature/widgets"));

    let dry_other = Command::new(bin)
        .env("HOME", &home)
        .args([
            "swarm",
            "--dry-run",
            tmp.path().to_str().unwrap(),
            "feature/cli-override",
        ])
        .output()
        .unwrap();
    assert!(dry_other.status.success());
    assert!(String::from_utf8_lossy(&dry_other.stdout)
        .contains("target branch: feature/cli-override"));

    // Fake docker script supporting coordinator, normal swarm workers (disjoint or conflicting via
    // TEST_CONFLICT_MODE=1), and the conflict-resolution merge agent!
    let merge_agent_marker = tmp.path().join("merge-agent-ran.txt");
    let coord_turn_file = tmp.path().join("coord-turn-merge");
    let fake_docker = fake_bin.join("docker");
    let script = format!(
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
    host_comms=""
    host_sock=""
    agent_name=""
    swarm_role=""
    swarm_branch=""
    merge_source=""
    target_branch=""
    author_name=""
    author_email=""
    workdir=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *:/comms) host_comms="${{arg%:/comms}}" ;;
                *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
            esac
        elif [ "$prev" = "-w" ]; then
            workdir="$arg"
        elif [ "$prev" = "-e" ]; then
            case "$arg" in
                ISOLATE_AGENT_NAME=*) agent_name="${{arg#ISOLATE_AGENT_NAME=}}" ;;
                ISOLATE_SWARM_ROLE=*) swarm_role="${{arg#ISOLATE_SWARM_ROLE=}}" ;;
                ISOLATE_SWARM_BRANCH=*) swarm_branch="${{arg#ISOLATE_SWARM_BRANCH=}}" ;;
                ISOLATE_SWARM_MERGE_SOURCE=*) merge_source="${{arg#ISOLATE_SWARM_MERGE_SOURCE=}}" ;;
                ISOLATE_SWARM_TARGET_BRANCH=*) target_branch="${{arg#ISOLATE_SWARM_TARGET_BRANCH=}}" ;;
                GIT_AUTHOR_NAME=*) author_name="${{arg#GIT_AUTHOR_NAME=}}" ;;
                GIT_AUTHOR_EMAIL=*) author_email="${{arg#GIT_AUTHOR_EMAIL=}}" ;;
            esac
        fi
        prev="$arg"
    done
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    # Coordinator agent container!
    if [ "$swarm_role" = "coordinator" ]; then
        turn_file="{coord_turn}-${{TEST_RUN_TAG:-default}}"
        if [ ! -f "$turn_file" ]; then
            echo 1 > "$turn_file"
            cat <<'EOF'
Starting coders and reviewer.
<ai_coordinator_status>
<done>false</done>
<summary>Launched coder-1, coder-2, and reviewer</summary>
<actions>
- action: start
  role: coder
  name: coder-1
- action: start
  role: coder
  name: coder-2
- action: start
  role: reviewer
  name: reviewer
</actions>
<wait>all</wait>
</ai_coordinator_status>
EOF
        else
            cat <<'EOF'
All workers finished cleanly.
<ai_coordinator_status>
<done>true</done>
<summary>All workers completed for merge</summary>
<actions>[]</actions>
</ai_coordinator_status>
EOF
        fi
        exit 0
    fi
    # Merge-conflict resolution agent container!
    if [ -n "$merge_source" ]; then
        printf '%s -> %s\n' "$merge_source" "$target_branch" >> {marker}
        printf 'resolved both coder-1 and coder-2\n' > "$workdir/README.md"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add README.md
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit --no-edit >/dev/null
        cat <<'EOF'
Resolved merge conflict in README.md.
<ai_agent_status>
<done>true</done>
<summary>Resolved README.md conflict combining both agents</summary>
<next_steps></next_steps>
<commit_message></commit_message>
</ai_agent_status>
EOF
        exit 0
    fi
    if [ -n "$swarm_branch" ]; then
        if [ "$TEST_CONFLICT_MODE" = "1" ]; then
            printf 'conflicting line from %s\n' "$agent_name" > "$workdir/README.md"
            GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
            GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
                git -C "$workdir" add README.md
            GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
            GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
                git -C "$workdir" -c commit.gpgsign=false commit -m "docs($agent_name): edit README" >/dev/null
        else
            printf 'work by %s\n' "$agent_name" > "$workdir/${{agent_name}}.txt"
            GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
            GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
                git -C "$workdir" add "${{agent_name}}.txt"
            GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
            GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
                git -C "$workdir" -c commit.gpgsign=false commit -m "feat($agent_name): add ${{agent_name}}.txt" >/dev/null
        fi
    fi
    ISOLATE_COMMS_SOCKET="$host_sock/comms.sock" ISOLATE_AGENT_NAME="$agent_name" node {cli_js} announce "online as $agent_name" >/dev/null
    cat <<EOF
Agent $agent_name finished.
<ai_agent_status>
<done>true</done>
<summary>$agent_name done</summary>
<next_steps></next_steps>
<commit_message>feat: $agent_name work</commit_message>
</ai_agent_status>
EOF
    exit 0
fi
exit 1
"#,
        server_js = server_js.display(),
        cli_js = cli_js.display(),
        marker = merge_agent_marker.display(),
        coord_turn = coord_turn_file.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);

    // 2. Clean multi-agent swarm run: creates `feature/widgets`, commits `.swarm/swarm.yaml`
    //    first, merges both coders via host git (no merge agent invoked), and deletes temporary `swarm/*` branches.
    let clean_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_RUN_TAG", "clean")
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/widgets",
        ])
        .output()
        .unwrap();
    assert!(
        clean_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_stdout = String::from_utf8_lossy(&clean_out.stdout);
    assert!(clean_stdout.contains("=== Swarm Git Merge (target: feature/widgets, created) ==="));
    assert!(clean_stdout.contains("Cleaned up 2 temporary swarm branch(es)."));
    assert!(!merge_agent_marker.exists(), "merge agent should not run on clean merge");
    assert_eq!(
        git_in(&target_dir, &["show", "feature/widgets:.swarm/swarm.yaml"]),
        fs::read_to_string(&project_file).unwrap()
    );
    assert_eq!(
        git_in(&target_dir, &["show", "feature/widgets:coder-1.txt"]).trim(),
        "work by coder-1"
    );
    assert_eq!(
        git_in(&target_dir, &["show", "feature/widgets:coder-2.txt"]).trim(),
        "work by coder-2"
    );
    assert!(git_in(&target_dir, &["branch", "--list", "swarm/*"]).trim().is_empty());

    // 3. Conflicting multi-agent swarm run with branch `feature/conflict-resolved`:
    //    commits `.swarm/swarm.yaml` first -> host merge hits conflict -> isolated merge agent
    //    runs -> resolves conflict and commits -> updates `feature/conflict-resolved` and deletes temporary `swarm/*` branches!
    let conflict_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_RUN_TAG", "conflict")
        .env("TEST_CONFLICT_MODE", "1")
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/conflict-resolved",
        ])
        .output()
        .unwrap();
    assert!(
        conflict_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&conflict_out.stderr)
    );
    let conflict_stdout = String::from_utf8_lossy(&conflict_out.stdout);
    assert!(conflict_stdout
        .contains("=== Swarm Git Merge (target: feature/conflict-resolved, created) ==="));
    assert!(conflict_stdout.contains("resolved by merge agent"));
    assert!(merge_agent_marker.exists(), "expected merge agent to run on conflict");
    let marker_text = fs::read_to_string(&merge_agent_marker).unwrap();
    assert!(marker_text.contains("-> feature/conflict-resolved"));
    assert_eq!(
        git_in(&target_dir, &["show", "feature/conflict-resolved:README.md"]).trim(),
        "resolved both coder-1 and coder-2"
    );
    assert!(git_in(&target_dir, &["branch", "--list", "swarm/*"]).trim().is_empty());
    assert_eq!(
        git_in(&target_dir, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn limit_enforcer_programmatically_enforces_all_project_limits() {
    let spec = ResolvedSwarmSpec {
        project_goal: Some("Build feature".to_string()),
        coordinator: ResolvedCoordinator {
            name: "coordinator".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: None,
            max_iterations: 10,
        },
        limits: ResolvedSwarmLimits {
            max_concurrent_agents: 2,
            max_total_agents: Some(3),
        },
        roles: vec![
            ResolvedSwarmRole {
                name: "coder".to_string(),
                command: "agy".to_string(),
                model: None,
                prompt: "Write code.".to_string(),
                readonly: false,
                max_concurrent: 2,
                max_total: Some(2),
                max_iterations: 4,
            },
            ResolvedSwarmRole {
                name: "reviewer".to_string(),
                command: "agy".to_string(),
                model: None,
                prompt: "Review code.".to_string(),
                readonly: true,
                max_concurrent: 1,
                max_total: Some(2),
                max_iterations: 2,
            },
        ],
    };

    let mut enforcer = SwarmLimitEnforcer::new(&spec);

    // 1. Unknown role rejected.
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "hacker".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(err, LimitViolation::UnknownRole { .. }));

    // 2. Reserved coordinator name rejected.
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: Some("coordinator".to_string()),
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(err, LimitViolation::ReservedAgentName { .. }));

    // 3. Invalid agent name rejected.
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: Some("../escape".to_string()),
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(err, LimitViolation::InvalidAgentName { .. }));

    // 4. Excessive or zero max_iterations rejected.
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "reviewer".to_string(),
            name: None,
            task: None,
            max_iterations: Some(3),
        })
        .unwrap_err();
    assert!(matches!(
        err,
        LimitViolation::MaxIterationsExceeded {
            requested: 3,
            limit: 2,
            ..
        }
    ));
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "reviewer".to_string(),
            name: None,
            task: None,
            max_iterations: Some(0),
        })
        .unwrap_err();
    assert!(matches!(err, LimitViolation::InvalidMaxIterations { requested: 0 }));

    // 5. Start reviewer-1 (readonly strictly preserved, active: 1/2 global, 1/1 reviewer).
    let rev1 = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "reviewer".to_string(),
            name: None,
            task: Some("Focus on auth".to_string()),
            max_iterations: Some(2),
        })
        .unwrap();
    assert_eq!(rev1.name, "reviewer-1");
    assert!(rev1.readonly);
    assert_eq!(rev1.max_iterations, 2);
    assert!(rev1.prompt.contains("Review code."));
    assert!(rev1.prompt.contains("Focus on auth"));

    // 6. Second concurrent reviewer rejected by per-role concurrent limit (1/1).
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "reviewer".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        LimitViolation::RoleConcurrentLimitReached {
            active: 1,
            limit: 1,
            ..
        }
    ));

    // 7. Start coder-1 -> active: 2/2 global, 1/2 coder.
    let c1 = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: Some("coder-alpha".to_string()),
            task: None,
            max_iterations: None,
        })
        .unwrap();
    assert_eq!(c1.name, "coder-alpha");
    assert!(!c1.readonly);
    assert_eq!(c1.max_iterations, 4);

    // 8. Second coder rejected by GLOBAL concurrent limit (2/2) even though coder allows 2!
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        LimitViolation::GlobalConcurrentLimitReached {
            active: 2,
            limit: 2
        }
    ));

    // 9. Releasing coder-alpha frees concurrent slot, but reusing its name is rejected!
    enforcer.release_active("coder");
    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: Some("coder-alpha".to_string()),
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(err, LimitViolation::DuplicateAgentName { .. }));

    // 10. Start coder-1 (auto-named) -> total_started = 3/3 global, coder started = 2/2.
    let c2 = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap();
    assert_eq!(c2.name, "coder-1");

    // 11. Releasing both active workers still cannot bypass global total limit (3/3)!
    enforcer.release_active("coder");
    enforcer.release_active("reviewer");
    assert_eq!(enforcer.active_total(), 0);
    assert_eq!(enforcer.total_started(), 3);

    let err = enforcer
        .try_reserve_start(&StartAgentRequest {
            role: "reviewer".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        LimitViolation::GlobalTotalLimitReached {
            started: 3,
            limit: 3
        }
    ));

    // 12. Verify per-role total limit independently when global total is higher.
    let mut role_total_spec = spec;
    role_total_spec.limits.max_total_agents = Some(10);
    let mut enforcer2 = SwarmLimitEnforcer::new(&role_total_spec);
    let _ = enforcer2
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap();
    enforcer2.release_active("coder");
    let _ = enforcer2
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap();
    enforcer2.release_active("coder");
    let err = enforcer2
        .try_reserve_start(&StartAgentRequest {
            role: "coder".to_string(),
            name: None,
            task: None,
            max_iterations: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        LimitViolation::RoleTotalLimitReached {
            started: 2,
            limit: 2,
            ..
        }
    ));
}

#[test]
fn parses_coordinator_status_xml_yaml_actions_and_wait_modes() {
    let xml_output = r#"
Inspecting project and starting workers.
<ai_coordinator_status>
<done>false</done>
<summary>
Started coder-1 and stopped stuck worker.
</summary>
<actions>
- action: stop
  agent: coder-old
  reason: stuck in loop
- action: start
  role: coder
  name: coder-1
  task: Implement parser
  max_iterations: 4
</actions>
<wait>step</wait>
<next_steps>Monitor coder-1 after iteration 1</next_steps>
</ai_coordinator_status>
"#;

    let parsed = parse_coordinator_status(xml_output).unwrap();
    assert_eq!(
        parsed,
        CoordinatorStatus {
            done: false,
            summary: "Started coder-1 and stopped stuck worker.".to_string(),
            actions: vec![
                CoordinatorAction::Stop {
                    agent: "coder-old".to_string(),
                    reason: Some("stuck in loop".to_string()),
                },
                CoordinatorAction::Start(StartAgentRequest {
                    role: "coder".to_string(),
                    name: Some("coder-1".to_string()),
                    task: Some("Implement parser".to_string()),
                    max_iterations: Some(4),
                }),
            ],
            wait: Some(CoordinatorWaitMode::Step),
            next_steps: Some("Monitor coder-1 after iteration 1".to_string()),
        }
    );

    // Pure YAML fallback inside <ai_coordinator_status>.
    let yaml_output = r#"
<ai_coordinator_status>
```yaml
done: true
summary: Everything verified
actions: []
wait: all
```
</ai_coordinator_status>
"#;
    let parsed_yaml = parse_coordinator_status(yaml_output).unwrap();
    assert!(parsed_yaml.done);
    assert_eq!(parsed_yaml.summary, "Everything verified");
    assert!(parsed_yaml.actions.is_empty());
    assert_eq!(parsed_yaml.wait, Some(CoordinatorWaitMode::All));

    // Detailed parse reports missing vs invalid actions.
    assert_eq!(
        parse_coordinator_status_detailed("no block"),
        CoordinatorStatusParse::Missing
    );
    assert!(matches!(
        parse_coordinator_status_detailed(
            "<ai_coordinator_status><done>false</done><actions>- action: start\n</actions></ai_coordinator_status>"
        ),
        CoordinatorStatusParse::Invalid(msg) if msg.contains("missing required 'role'")
    ));
    assert!(matches!(
        parse_coordinator_status_detailed(
            "<ai_coordinator_status><done>false</done><wait>forever</wait></ai_coordinator_status>"
        ),
        CoordinatorStatusParse::Invalid(msg) if msg.contains("unsupported <wait>")
    ));
}

#[test]
fn coordinator_manages_worker_lifetimes_and_enforces_limits_independently() {
    let tmp = TempDir::new("coord-limits-enforcement");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let repo_info = ensure_git_repository(&repo).unwrap();
    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let spec = ResolvedSwarmSpec {
        project_goal: Some("Implement and review widget".to_string()),
        coordinator: ResolvedCoordinator {
            name: "coordinator".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: Some("Keep concurrency strict.".to_string()),
            max_iterations: 6,
        },
        limits: ResolvedSwarmLimits {
            max_concurrent_agents: 2,
            max_total_agents: Some(2),
        },
        roles: vec![
            ResolvedSwarmRole {
                name: "coder".to_string(),
                command: "agy".to_string(),
                model: None,
                prompt: "Implement widget.".to_string(),
                readonly: false,
                max_concurrent: 1,
                max_total: Some(1),
                max_iterations: 3,
            },
            ResolvedSwarmRole {
                name: "reviewer".to_string(),
                command: "agy".to_string(),
                model: None,
                prompt: "Review widget.".to_string(),
                readonly: true,
                max_concurrent: 1,
                max_total: Some(1),
                max_iterations: 2,
            },
        ],
    };

    let opts = CoordinatedSwarmOptions {
        spec,
        comms_socket_dir: sock_dir,
        base_overrides: InvocationOverrides::default(),
    };
    let mut git_guard = SwarmGitGuard::new_dynamic(repo_info, None);
    let inspector = GitWorktreeInspector;
    let mut log_buf: Vec<u8> = Vec::new();

    let coord_turns = AtomicUsize::new(0);
    let coord_prompts: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let spawned_workers: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let result = run_coordinated_swarm_with_log(
        &cfg,
        &opts,
        &ctx,
        &mut git_guard,
        &inspector,
        &mut log_buf,
        |agent_name, inv, _cancel, _on_line| {
            let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
            let prompt = inv.args[print_idx + 1].clone();

            if agent_name == "coordinator" {
                coord_prompts.lock().unwrap().push(prompt);
                let turn = coord_turns.fetch_add(1, Ordering::SeqCst) + 1;
                let stdout = match turn {
                    1 => r#"
Trying to start more workers than allowed!
<ai_coordinator_status>
<done>false</done>
<summary>Attempted multiple starts</summary>
<actions>
- action: start
  role: coder
  name: coder-1
  task: Implement widget core
- action: start
  role: coder
  name: coder-excess
  task: Should be rejected by per-role limit
- action: start
  role: hacker
  task: Should be rejected as unknown role
- action: start
  role: reviewer
  max_iterations: 99
  task: Should be rejected for exceeding max_iterations
</actions>
<wait>all</wait>
</ai_coordinator_status>
"#,
                    2 => r#"
Now starting reviewer within limits, plus trying a second coder beyond total limit.
<ai_coordinator_status>
<done>false</done>
<summary>Started reviewer after coder-1 completed</summary>
<actions>
- action: start
  role: reviewer
  name: reviewer-1
  max_iterations: 2
- action: start
  role: coder
  name: coder-2
</actions>
<wait>all</wait>
</ai_coordinator_status>
"#,
                    3 => r#"
Trying one more start beyond global max_total_agents=2, then finishing on next turn.
<ai_coordinator_status>
<done>false</done>
<summary>Testing global total cap</summary>
<actions>
- action: start
  role: reviewer
  name: reviewer-2
</actions>
</ai_coordinator_status>
"#,
                    4 => r#"
All work complete within project limits.
<ai_coordinator_status>
<done>true</done>
<summary>Widget implemented by coder-1 and reviewed by reviewer-1</summary>
<actions>[]</actions>
</ai_coordinator_status>
"#,
                    _ => panic!("unexpected coordinator turn {turn}"),
                };
                return Ok(RunOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout: stdout.to_string(),
                });
            }

            spawned_workers.lock().unwrap().push(agent_name.to_string());
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: format!(
                    "<ai_agent_status>\n\
                     <done>true</done>\n\
                     <summary>{agent_name} finished</summary>\n\
                     <commit_message>feat: {agent_name}</commit_message>\n\
                     </ai_agent_status>\n"
                ),
            })
        },
    )
    .unwrap();

    // Only the 2 legal workers ever actually ran!
    let workers = spawned_workers.lock().unwrap().clone();
    assert_eq!(workers, vec!["coder-1".to_string(), "reviewer-1".to_string()]);
    assert_eq!(result.coordinator_iterations, 4);
    assert_eq!(result.agents.len(), 2);
    assert_eq!(result.limit_rejections.len(), 5);

    // Verify Turn 1 prompt communicated limits, and Turn 2/4 prompts fed back rejections!
    let prompts = coord_prompts.lock().unwrap();
    assert!(prompts[0].contains("Global concurrent worker limit: `0/2`"));
    assert!(prompts[0].contains("Global total worker starts limit: `0/2`"));
    assert!(prompts[0].contains("Role `coder`:"));
    assert!(prompts[0].contains("concurrent limit: `0/1`"));
    assert!(prompts[0].contains("Role `reviewer`:"));
    assert!(prompts[0].contains("max_iterations per instance: `2`"));
    assert!(prompts[0].contains("Keep concurrency strict."));

    assert!(prompts[1].contains("REJECTED start(role=coder)"));
    assert!(prompts[1].contains("REJECTED start(role=hacker)"));
    assert!(prompts[1].contains("REJECTED start(role=reviewer)"));
    assert!(prompts[1].contains("exceeds project limit 2"));
    assert!(prompts[1].contains("`coder-1` (role `coder`): COMPLETED"));

    assert!(prompts[3].contains("global total agent limit reached (2/2"));

    let _ = git_guard.finalize(&[]);
}

#[test]
fn coordinator_stops_running_worker_frees_slot_and_excludes_stopped_branch_from_merge() {
    let tmp = TempDir::new("coord-stop-and-replace");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let repo_info = ensure_git_repository(&repo).unwrap();
    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    // Strict concurrency limit = 1, max_total = 2.
    let spec = ResolvedSwarmSpec {
        project_goal: Some("Implement clean solution".to_string()),
        coordinator: ResolvedCoordinator {
            name: "coordinator".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: None,
            max_iterations: 6,
        },
        limits: ResolvedSwarmLimits {
            max_concurrent_agents: 1,
            max_total_agents: Some(2),
        },
        roles: vec![ResolvedSwarmRole {
            name: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "Write code.".to_string(),
            readonly: false,
            max_concurrent: 1,
            max_total: Some(2),
            max_iterations: 4,
        }],
    };

    let opts = CoordinatedSwarmOptions {
        spec,
        comms_socket_dir: sock_dir,
        base_overrides: InvocationOverrides::default(),
    };
    let mut git_guard =
        SwarmGitGuard::new_dynamic(repo_info.clone(), Some("feature/clean".to_string()));
    let inspector = GitWorktreeInspector;
    let mut log_buf: Vec<u8> = Vec::new();

    let coord_turns = AtomicUsize::new(0);
    let bad_iters = AtomicUsize::new(0);
    let coord_prompts: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let result = run_coordinated_swarm_with_log(
        &cfg,
        &opts,
        &ctx,
        &mut git_guard,
        &inspector,
        &mut log_buf,
        |agent_name, inv, cancel, _on_line| {
            let print_idx = inv.args.iter().position(|a| a == "--print").unwrap();
            let prompt = inv.args[print_idx + 1].clone();
            let w_idx = inv.args.iter().position(|a| a == "-w").unwrap();
            let workdir = PathBuf::from(&inv.args[w_idx + 1]);

            if agent_name == "coordinator" {
                coord_prompts.lock().unwrap().push(prompt);
                let turn = coord_turns.fetch_add(1, Ordering::SeqCst) + 1;
                let stdout = match turn {
                    1 => r#"
Starting coder-bad and waiting one iteration step to inspect progress.
<ai_coordinator_status>
<done>false</done>
<summary>Started coder-bad</summary>
<actions>
- action: start
  role: coder
  name: coder-bad
</actions>
<wait>step</wait>
</ai_coordinator_status>
"#,
                    2 => r#"
Prematurely claiming done while coder-bad is still running (orchestrator must reject!).
<ai_coordinator_status>
<done>true</done>
<summary>Premature done</summary>
<actions>[]</actions>
</ai_coordinator_status>
"#,
                    3 => r#"
Stopping coder-bad and starting replacement coder-good in the same turn (within count=1!).
<ai_coordinator_status>
<done>false</done>
<summary>Stopped coder-bad and started coder-good</summary>
<actions>
- action: stop
  agent: coder-bad
  reason: off track
- action: start
  role: coder
  name: coder-good
  task: Write clean solution
</actions>
<wait>all</wait>
</ai_coordinator_status>
"#,
                    4 => r#"
coder-good finished cleanly.
<ai_coordinator_status>
<done>true</done>
<summary>Swarm completed with coder-good</summary>
<actions>[]</actions>
</ai_coordinator_status>
"#,
                    _ => panic!("unexpected coordinator turn {turn}"),
                };
                return Ok(RunOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout: stdout.to_string(),
                });
            }

            if agent_name == "coder-bad" {
                let iter = bad_iters.fetch_add(1, Ordering::SeqCst) + 1;
                if iter == 1 {
                    // Commits unwanted file in iteration 1 and continues to iteration 2.
                    fs::write(workdir.join("bad.txt"), "wrong approach\n").unwrap();
                    git_in(&workdir, &["add", "bad.txt"]);
                    git_in(
                        &workdir,
                        &["-c", "commit.gpgsign=false", "commit", "-m", "bad wip"],
                    );
                    return Ok(RunOutput {
                        exit_code: Some(0),
                        success: true,
                        stdout: "<ai_agent_status><done>false</done><summary>Working on bad approach</summary><next_steps>Keep going</next_steps></ai_agent_status>".to_string(),
                    });
                }
                // Iteration 2 blocks until coordinator cancels this worker!
                let cancelled = cancel
                    .expect("worker must have CancelToken")
                    .wait_cancelled_timeout(Duration::from_secs(5));
                assert!(cancelled, "expected coder-bad to be cancelled by coordinator");
                return Ok(RunOutput {
                    exit_code: None,
                    success: false,
                    stdout: String::new(),
                });
            }

            if agent_name == "coder-good" {
                fs::write(workdir.join("good.txt"), "clean solution\n").unwrap();
                git_in(&workdir, &["add", "good.txt"]);
                git_in(
                    &workdir,
                    &["-c", "commit.gpgsign=false", "commit", "-m", "feat: clean solution"],
                );
                return Ok(RunOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout: "<ai_agent_status><done>true</done><summary>Wrote clean solution</summary><commit_message>feat: clean solution</commit_message></ai_agent_status>".to_string(),
                });
            }

            panic!("unexpected agent {agent_name}");
        },
    )
    .unwrap();

    assert_eq!(result.coordinator_iterations, 4);
    assert!(result.limit_rejections.is_empty());

    // Turn 3 prompt must show orchestrator rejecting premature `<done>true</done>`.
    let prompts = coord_prompts.lock().unwrap();
    assert!(prompts[2].contains("still running"));
    assert!(prompts[3].contains("`coder-bad` (role `coder`): STOPPED"));
    assert!(prompts[3].contains("`coder-good` (role `coder`): COMPLETED"));

    let bad_agent = result.agents.iter().find(|a| a.name == "coder-bad").unwrap();
    assert!(matches!(
        &bad_agent.state,
        ManagedAgentState::Stopped {
            reason: Some(r),
            ..
        } if r == "off track"
    ));
    let good_agent = result
        .agents
        .iter()
        .find(|a| a.name == "coder-good")
        .unwrap();
    assert!(matches!(
        good_agent.state,
        ManagedAgentState::Completed { .. }
    ));

    // Finalize worktrees and merge ONLY completed branches into `feature/clean`.
    let skip_auto: BTreeSet<String> = result
        .agents
        .iter()
        .filter(|a| !matches!(a.state, ManagedAgentState::Completed { .. }))
        .map(|a| a.name.clone())
        .collect();
    let branch_outcomes = git_guard.finalize_with_skip_auto_commit(&[], &skip_auto);
    let mergeable: Vec<_> = branch_outcomes
        .iter()
        .filter(|b| b.kept && !skip_auto.contains(&b.agent_name))
        .cloned()
        .collect();
    assert_eq!(mergeable.len(), 1);
    assert_eq!(mergeable[0].agent_name, "coder-good");

    let merge_res =
        merge_swarm_branches(&repo_info, "feature/clean", &mergeable, |_| unreachable!()).unwrap();
    assert!(merge_res.branch_created);
    assert_eq!(
        git_in(&repo, &["show", "feature/clean:good.txt"]).trim(),
        "clean solution"
    );
    // Stopped agent's `bad.txt` was NOT merged into `feature/clean`!
    let bad_show = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["show", "feature/clean:bad.txt"])
        .output()
        .unwrap();
    assert!(!bad_show.status.success());
}

#[test]
fn coordinator_recovers_from_worker_failure_and_completes_swarm() {
    let tmp = TempDir::new("coord-worker-recovery");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let repo_info = ensure_git_repository(&repo).unwrap();
    let sock_dir = tmp.path().join("comms-sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let spec = ResolvedSwarmSpec {
        project_goal: Some("Recover from crash".to_string()),
        coordinator: ResolvedCoordinator {
            name: "coordinator".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: None,
            max_iterations: 5,
        },
        limits: ResolvedSwarmLimits {
            max_concurrent_agents: 1,
            max_total_agents: Some(3),
        },
        roles: vec![ResolvedSwarmRole {
            name: "coder".to_string(),
            command: "agy".to_string(),
            model: None,
            prompt: "Do work.".to_string(),
            readonly: false,
            max_concurrent: 1,
            max_total: Some(3),
            max_iterations: 2,
        }],
    };
    let opts = CoordinatedSwarmOptions {
        spec,
        comms_socket_dir: sock_dir,
        base_overrides: InvocationOverrides::default(),
    };
    let mut git_guard = SwarmGitGuard::new_dynamic(repo_info, None);
    let inspector = GitWorktreeInspector;
    let mut log_buf: Vec<u8> = Vec::new();
    let coord_turns = AtomicUsize::new(0);

    let result = run_coordinated_swarm_with_log(
        &cfg,
        &opts,
        &ctx,
        &mut git_guard,
        &inspector,
        &mut log_buf,
        |agent_name, _inv, _cancel, _on_line| {
            if agent_name == "coordinator" {
                let turn = coord_turns.fetch_add(1, Ordering::SeqCst) + 1;
                let stdout = match turn {
                    1 => "<ai_coordinator_status><done>false</done><summary>Start coder-1</summary><actions>- action: start\n  role: coder\n</actions><wait>any</wait></ai_coordinator_status>",
                    2 => "<ai_coordinator_status><done>false</done><summary>coder-1 failed; start coder-2</summary><actions>- action: start\n  role: coder\n</actions><wait>any</wait></ai_coordinator_status>",
                    3 => "<ai_coordinator_status><done>true</done><summary>Recovered with coder-2</summary><actions>[]</actions></ai_coordinator_status>",
                    _ => panic!("unexpected turn"),
                };
                return Ok(RunOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout: stdout.to_string(),
                });
            }
            if agent_name == "coder-1" {
                return Ok(RunOutput {
                    exit_code: Some(1),
                    success: false,
                    stdout: "simulated crash".to_string(),
                });
            }
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: "<ai_agent_status><done>true</done><summary>coder-2 succeeded</summary><commit_message>fix: recovered</commit_message></ai_agent_status>".to_string(),
            })
        },
    )
    .unwrap();

    assert_eq!(result.agents.len(), 2);
    assert!(matches!(
        result.agents[0].state,
        ManagedAgentState::Failed { .. }
    ));
    assert!(matches!(
        result.agents[1].state,
        ManagedAgentState::Completed { .. }
    ));
    let _ = git_guard.finalize(&[]);
}

#[test]
fn cli_swarm_e2e_coordinator_enforces_limits_and_stops_running_container() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("cli-coord-stop-limits");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("server.js");
    let stop_log = tmp.path().join("docker-stop.log");
    let coord_turn = tmp.path().join("coord-turn");

    fs::create_dir_all(&target_dir).unwrap();
    init_git_repo(&target_dir);
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(&server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    fs::write(
        &project_file,
        format!(
            r#"cwd: {}
commdir: {}
branch: feature/coord-verified
prompt: Build widget cleanly
limits:
  max_concurrent_agents: 1
  max_total_agents: 2
coordinator:
  name: lead
  max_iterations: 8
agents:
  - name: coder
    count: 1
    max_total: 2
    prompt: Implement widget.
"#,
            target_dir.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
set -e
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}}}}]'
    exit 0
fi
if [ "$1" = "stop" ]; then
    printf '%s\n' "$*" >> {stop_log}
    exit 0
fi
if [ "$1" = "run" ]; then
    host_comms=""
    host_sock=""
    agent_name=""
    swarm_role=""
    author_name=""
    author_email=""
    workdir=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *:/comms) host_comms="${{arg%:/comms}}" ;;
                *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
            esac
        elif [ "$prev" = "-w" ]; then
            workdir="$arg"
        elif [ "$prev" = "-e" ]; then
            case "$arg" in
                ISOLATE_AGENT_NAME=*) agent_name="${{arg#ISOLATE_AGENT_NAME=}}" ;;
                ISOLATE_SWARM_ROLE=*) swarm_role="${{arg#ISOLATE_SWARM_ROLE=}}" ;;
                GIT_AUTHOR_NAME=*) author_name="${{arg#GIT_AUTHOR_NAME=}}" ;;
                GIT_AUTHOR_EMAIL=*) author_email="${{arg#GIT_AUTHOR_EMAIL=}}" ;;
            esac
        fi
        prev="$arg"
    done
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    if [ "$swarm_role" = "coordinator" ]; then
        turn=1
        if [ -f {coord_turn} ]; then
            turn=$(( $(cat {coord_turn}) + 1 ))
        fi
        echo "$turn" > {coord_turn}
        if [ "$turn" -eq 1 ]; then
            # Attempt to start 2 coders despite max_concurrent=1; host must reject coder-excess!
            cat <<'EOF'
Starting slow-coder and attempting excess start.
<ai_coordinator_status>
<done>false</done>
<summary>Attempted two starts</summary>
<actions>
- action: start
  role: coder
  name: slow-coder
- action: start
  role: coder
  name: excess-coder
</actions>
<wait>none</wait>
</ai_coordinator_status>
EOF
        elif [ "$turn" -eq 2 ]; then
            # Stop running slow-coder container and replace with fast-coder!
            cat <<'EOF'
Stopping slow-coder and starting fast-coder.
<ai_coordinator_status>
<done>false</done>
<summary>Replaced slow-coder with fast-coder</summary>
<actions>
- action: stop
  agent: slow-coder
  reason: too slow
- action: start
  role: coder
  name: fast-coder
</actions>
<wait>all</wait>
</ai_coordinator_status>
EOF
        else
            cat <<'EOF'
Done!
<ai_coordinator_status>
<done>true</done>
<summary>fast-coder delivered the widget</summary>
<actions>[]</actions>
</ai_coordinator_status>
EOF
        fi
        exit 0
    fi

    if [ "$agent_name" = "slow-coder" ]; then
        sleep 30
        exit 0
    fi

    if [ "$agent_name" = "fast-coder" ]; then
        printf 'fast widget\n' > "$workdir/widget.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add widget.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat: add widget" >/dev/null
        cat <<'EOF'
<ai_agent_status>
<done>true</done>
<summary>Implemented widget</summary>
<commit_message>feat: add widget</commit_message>
</ai_agent_status>
EOF
        exit 0
    fi
    exit 1
fi
exit 1
"#,
        stop_log = stop_log.display(),
        server_js = server_js.display(),
        coord_turn = coord_turn.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "swarm",
            "--no-prompt",
            tmp.path().to_str().unwrap(),
            "feature/coord-verified",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("=== Swarm Summary (coordinator 'lead', 3 turns, 2 workers) ==="));
    assert!(stdout.contains("'slow-coder' (role 'coder') stopped"));
    assert!(stdout.contains("'fast-coder' (role 'coder') completed"));
    assert!(stdout.contains("Programmatically enforced limit rejections (1):"));
    assert!(stdout.contains("global concurrent agent limit reached (1/1 active"));
    assert!(stdout.contains("=== Swarm Git Merge (target: feature/coord-verified, created) ==="));

    // Verify `docker stop` was actually called for the stopped worker's named container!
    let stops = fs::read_to_string(&stop_log).unwrap();
    assert!(
        stops.contains("ai-swarm-slow-coder-"),
        "expected docker stop on named slow-coder container, got:\n{stops}"
    );
    assert_eq!(
        git_in(&target_dir, &["show", "feature/coord-verified:widget.txt"]).trim(),
        "fast widget"
    );
}
