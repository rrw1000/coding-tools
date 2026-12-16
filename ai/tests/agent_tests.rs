use ai::agent::git::{
    stage_and_commit, write_commit_message, GitWorktreeInspector, WorktreeInspector,
    WorktreeSnapshot, COMMIT_MSG_FILENAME,
};
use ai::agent::{
    build_agent_command_args, build_first_invocation, parse_iteration_status, run_agent_loop,
    run_agent_loop_with_log, validate_agent_command, AgentOptions, IterationStatus,
};
use ai::isolate::config::{
    default_config_path, ubuntu_image, BackendKind, Config, DEFAULT_CONFIG_YAML,
};
use ai::isolate::runner::{
    build_invocation, HostContext, Invocation, InvocationOverrides, RunOutput,
};
use std::cell::RefCell;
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

    let commdir = tmp.path().join("comms");
    fs::create_dir_all(&commdir).unwrap();
    let canonical_commdir = fs::canonicalize(&commdir).unwrap();

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let opts = AgentOptions {
        command: "agy".to_string(),
        name: "coder-1".to_string(),
        commdir: commdir.clone(),
        prompt: "add a greeting function".to_string(),
        max_iterations: 5,
        overrides: InvocationOverrides::default(),
    };
    let inspector = SequenceInspector::new(vec![WorktreeSnapshot::default()]);

    let agent_inv = build_first_invocation(&cfg, &opts, &ctx, &inspector).unwrap();

    // Must not pass -t even when host stdin/stdout is a TTY (so stdout can be captured cleanly).
    assert_eq!(agent_inv.program, "docker");
    assert!(!agent_inv.args.contains(&"-t".to_string()));
    let comms_mount = format!("{}:/comms", canonical_commdir.display());
    assert!(agent_inv.args.windows(2).any(|w| w == ["-v", &comms_mount]));
    assert!(agent_inv.args.windows(2).any(|w| w == ["--add-dir", "/comms"]));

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
    assert!(rendered_prompt.contains("/comms"));
    assert!(rendered_prompt.contains("<date>_<time>_coder-1.txt"));
    assert!(rendered_prompt.contains("<ai_agent_status>"));

    let expected_args = build_agent_command_args("agy", rendered_prompt).unwrap();
    let mut non_tty_ctx = ctx.clone();
    non_tty_ctx.is_tty = false;
    let isolate_inv = build_invocation(
        &cfg,
        "agy",
        &expected_args,
        &InvocationOverrides {
            comms_dir: Some(commdir.clone()),
            ..InvocationOverrides::default()
        },
        &non_tty_ctx,
    )
    .unwrap();
    assert_eq!(agent_inv, isolate_inv);

    // Same equivalence check for bwrap backend and ubuntu override.
    let bwrap_opts = AgentOptions {
        command: "agy".to_string(),
        name: "bwrap-agent".to_string(),
        commdir: commdir.clone(),
        prompt: "check bwrap".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            docker_image: None,
            workdir_access: None,
            comms_dir: Some(commdir.clone()),
            extra_copies: Vec::new(),
        },
    };
    let bwrap_agent = build_first_invocation(&cfg, &bwrap_opts, &ctx, &inspector).unwrap();
    assert_eq!(bwrap_agent.program, "bwrap");
    assert!(bwrap_agent.args.windows(3).any(|w| {
        w == [
            "--bind",
            &canonical_commdir.display().to_string(),
            "/comms",
        ]
    }));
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
        &bwrap_opts.overrides,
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
        name: "coder-1".to_string(),
        commdir: commdir.clone(),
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
            name: bad_name.to_string(),
            commdir: commdir.clone(),
            prompt: "hi".to_string(),
            max_iterations: 3,
            overrides: InvocationOverrides::default(),
        };
        assert!(
            build_first_invocation(&cfg, &bad_opts, &ctx, &inspector).is_err(),
            "expected error for invalid agent name {bad_name:?}"
        );
    }

    // Rejects a regular file as commdir.
    let file_comm = tmp.path().join("not-a-dir.txt");
    fs::write(&file_comm, "x").unwrap();
    let file_comm_opts = AgentOptions {
        command: "agy".to_string(),
        name: "coder-1".to_string(),
        commdir: file_comm,
        prompt: "hi".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    assert!(build_first_invocation(&cfg, &file_comm_opts, &ctx, &inspector)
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
        name: "feature-agent".to_string(),
        commdir: tmp.path().join("comms"),
        prompt: "implement feature X with tests".to_string(),
        max_iterations: 5,
        overrides: InvocationOverrides {
            backend: None,
            docker_image: Some(ubuntu_image("24.04").unwrap()),
            workdir_access: None,
            comms_dir: None,
            extra_copies: Vec::new(),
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
        name: "typo-fixer".to_string(),
        commdir: tmp.path().join("comms"),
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
        name: "endless-agent".to_string(),
        commdir: tmp.path().join("comms"),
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
        name: "head-checker".to_string(),
        commdir: tmp.path().join("comms"),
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
fn cli_agent_e2e_dry_run_and_command_validation() {
    let tmp = TempDir::new("cli-agent-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let local_bin = home.join(".local/bin");
    let host_gemini_cfg = home.join(".gemini/config");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&comm_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&host_gemini_cfg).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(host_gemini_cfg.join("prefs.yaml"), "foo: bar\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Using `bash` as the agent command errors out cleanly.
    let bash_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "bash",
            "do something",
        ])
        .output()
        .unwrap();
    assert!(!bash_out.status.success());
    let bash_stderr = String::from_utf8_lossy(&bash_out.stderr);
    assert!(
        bash_stderr.contains("bash") && bash_stderr.contains("agy"),
        "unexpected stderr: {bash_stderr}"
    );

    // 2. `ai agent --dry-run <cwd> <commdir> <name> agy <prompt>` initializes default config and outputs
    //    the exact isolated Docker invocation with `/comms` mount and agy headless print flags.
    let dry_run = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--dry-run",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "add a README file",
        ])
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
    let expected_mount = format!(
        "{}:{}",
        canonical_target.display(),
        canonical_target.display()
    );
    assert!(stdout.contains(&expected_mount));
    assert!(stdout.contains(&format!("-v {}:/comms", canonical_comm.display())));
    assert!(stdout.contains("--add-dir /comms"));
    assert!(stdout.contains(&format!("-w {}", canonical_target.display())));
    assert!(stdout.contains(&format!("--tmpfs '{}:rw,", home.display())));
    assert!(stdout.contains(" isolate "));
    assert!(stdout.contains("/usr/local/bin/agy"));
    assert!(stdout.contains("--dangerously-skip-permissions"));
    assert!(stdout.contains("--output-format text"));
    assert!(stdout.contains("--print"));
    assert!(stdout.contains("coder-1"));
    assert!(stdout.contains("<date>_<time>_coder-1.txt"));
    assert!(stdout.contains("add a README file"));

    // 3. `--ubuntu` is rejected on `agent` (moved to `build` / `rebuild`), while `--backend bwrap` works.
    let ubuntu_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--ubuntu",
            "24.04",
            "--dry-run",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "fix bug",
        ])
        .output()
        .unwrap();
    assert!(!ubuntu_out.status.success());

    let bwrap_out = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--backend",
            "bwrap",
            "--dry-run",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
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
    assert!(bwrap_stdout.starts_with("bwrap "));
    assert!(bwrap_stdout.contains(&format!(
        "--bind {} {}",
        canonical_target.display(),
        canonical_target.display()
    )));
    assert!(bwrap_stdout.contains(&format!("--bind {} /comms", canonical_comm.display())));
    assert!(bwrap_stdout.contains("/run/isolate-bin/agy"));

    // 4. Invalid `--max-iterations 0` and blank prompt fail cleanly.
    let zero_iter = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            "--max-iterations",
            "0",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "fix bug",
        ])
        .output()
        .unwrap();
    assert!(!zero_iter.status.success());

    let empty_prompt = Command::new(bin)
        .env("HOME", &home)
        .args([
            "agent",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "   ",
        ])
        .output()
        .unwrap();
    assert!(!empty_prompt.status.success());
}

#[test]
fn cli_agent_errors_when_isolate_image_is_missing_and_runs_when_present() {
    let tmp = TempDir::new("cli-agent-image-check");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let state_file = tmp.path().join("image-exists");
    let docker_log = tmp.path().join("docker.log");

    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let fake_docker = fake_bin.join("docker");
    let script = format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    if [ -f {state} ] && [ "$3" = "isolate" ]; then
        exit 0
    fi
    echo "Error response from daemon: No such image: $3" >&2
    exit 1
fi
if [ "$1" = "run" ]; then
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
            "agent",
            "--no-prompt",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "do work",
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

    // 2. Once `isolate` image exists, `ai agent` creates a missing `commdir` and proceeds to run.
    fs::write(&state_file, "present").unwrap();
    assert!(!comm_dir.exists());
    let ok_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "agent",
            "--no-prompt",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "do work",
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
    assert!(ok_stdout.contains("Agent Completed (1 iteration)"));
    assert!(ok_stdout.contains("chore: complete change"));
    let final_log = fs::read_to_string(&docker_log).unwrap();
    assert!(final_log.contains(" isolate "));
}

#[test]
fn cli_agent_suggests_deleting_old_config_when_image_lacks_net_init() {
    let tmp = TempDir::new("cli-agent-old-config");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let docker_log = tmp.path().join("docker.log");

    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&comm_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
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
            "agent",
            "--no-prompt",
            target_dir.to_str().unwrap(),
            comm_dir.to_str().unwrap(),
            "coder-1",
            "agy",
            "do work",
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
        name: "logger-agent".to_string(),
        commdir: tmp.path().join("comms"),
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
    assert!(log_text.contains("[ai agent] Starting autonomous run"));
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
