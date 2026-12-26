use ai::project::{
    create_project_file, derive_agent_name, load_project, NewProjectOptions,
    DEFAULT_COORDINATOR_MAX_ITERATIONS, DEFAULT_COORDINATOR_NAME, DEFAULT_COORDINATOR_PROMPT,
    DEFAULT_PROJECT_BRANCH, DEFAULT_PROJECT_FILENAME, DEFAULT_PROJECT_PROMPT,
};
use std::fs;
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
            "project-test-{prefix}-{nanos}-{}",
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

#[test]
fn create_and_load_project_yaml_with_relative_and_tilde_paths() {
    let tmp = TempDir::new("create-load");
    let home = tmp.path().join("home");
    let work_dir = tmp.path().join("my-app");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    // 1. Creating a default project file in `my-app/swarm.yaml` derives name `my-app`
    //    and round-trips through `load_project` with relative paths resolved against `my-app`.
    let default_file = work_dir.join(DEFAULT_PROJECT_FILENAME);
    assert_eq!(DEFAULT_PROJECT_FILENAME, "swarm.yaml");
    let created = create_project_file(&NewProjectOptions {
        path: default_file.clone(),
        ..NewProjectOptions::default()
    })
    .unwrap();
    assert_eq!(created, default_file);
    assert!(default_file.is_file());

    let loaded = load_project(&default_file, &home).unwrap();
    assert_eq!(loaded.name, "my-app");
    assert_eq!(loaded.cwd, work_dir.join("."));
    assert_eq!(loaded.commdir, work_dir.join("./comms"));
    assert_eq!(loaded.branch.as_deref(), Some(DEFAULT_PROJECT_BRANCH));
    assert_eq!(loaded.prompt.as_deref(), Some(DEFAULT_PROJECT_PROMPT));
    assert_eq!(loaded.limits.max_concurrent_agents, Some(2));
    assert_eq!(loaded.limits.max_total_agents, Some(6));
    assert_eq!(
        loaded.coordinator.name.as_deref(),
        Some(DEFAULT_COORDINATOR_NAME)
    );
    assert_eq!(loaded.coordinator.command.as_deref(), Some("agy"));
    assert_eq!(
        loaded.coordinator.max_iterations,
        Some(DEFAULT_COORDINATOR_MAX_ITERATIONS)
    );
    assert_eq!(
        loaded.coordinator.prompt.as_deref().map(str::trim),
        Some(DEFAULT_COORDINATOR_PROMPT)
    );
    let default_spec = loaded
        .resolve_swarm_spec(None, None, None, 10, None)
        .unwrap();
    assert_eq!(default_spec.coordinator.name, DEFAULT_COORDINATOR_NAME);
    assert_eq!(
        default_spec.coordinator.prompt.as_deref(),
        Some(DEFAULT_COORDINATOR_PROMPT)
    );
    assert_eq!(loaded.agents.len(), 2);
    assert_eq!(loaded.agents[0].name, "coder");
    assert_eq!(loaded.agents[0].count, 1);
    assert!(!loaded.agents[0].readonly);
    assert_eq!(loaded.agents[1].name, "reviewer");
    assert_eq!(loaded.agents[1].count, 1);
    assert!(loaded.agents[1].readonly);

    // 2. Refuses to overwrite existing file unless `force: true`.
    let dup_err = create_project_file(&NewProjectOptions {
        path: default_file.clone(),
        ..NewProjectOptions::default()
    })
    .unwrap_err();
    assert!(dup_err.to_string().contains("already exists"));

    // 3. Overwriting with `--force` and special characters (colons, hashes, multiline prompt)
    //    produces valid YAML that round-trips identically.
    create_project_file(&NewProjectOptions {
        path: default_file.clone(),
        name: Some("worker_1".to_string()),
        cwd: Some("~/repo".to_string()),
        commdir: Some("~/shared/comms".to_string()),
        branch: Some("feature/widgets".to_string()),
        prompt: Some("Step 1: fix #42\nStep 2: add tests".to_string()),
        force: true,
    })
    .unwrap();
    let reloaded = load_project(&default_file, &home).unwrap();
    assert_eq!(reloaded.name, "worker_1");
    assert_eq!(reloaded.cwd, home.join("repo"));
    assert_eq!(reloaded.commdir, home.join("shared/comms"));
    assert_eq!(reloaded.branch.as_deref(), Some("feature/widgets"));
    assert_eq!(
        reloaded.prompt.as_deref(),
        Some("Step 1: fix #42\nStep 2: add tests")
    );

    // Invalid branch names in project YAML or NewProjectOptions are rejected.
    let bad_branch_err = create_project_file(&NewProjectOptions {
        path: tmp.path().join("bad-branch.yaml"),
        branch: Some("bad..branch".to_string()),
        ..NewProjectOptions::default()
    })
    .unwrap_err();
    assert!(bad_branch_err.to_string().contains("branch"));

    let bad_yaml = tmp.path().join("bad-branch-load.yaml");
    fs::write(
        &bad_yaml,
        "cwd: ./my-app\ncommdir: ./comms\nbranch: -starts-with-dash\nprompt: hi\n",
    )
    .unwrap();
    assert!(load_project(&bad_yaml, &home).is_err());

    // 4. Minimal hand-written YAML omitting `name` derives a valid name from the file stem.
    let minimal = tmp.path().join("backend-worker.yaml");
    fs::write(
        &minimal,
        "cwd: ./my-app\ncommdir: ./comms\nprompt: audit auth\n",
    )
    .unwrap();
    let loaded_min = load_project(&minimal, &home).unwrap();
    assert_eq!(loaded_min.name, "backend-worker");
    assert_eq!(loaded_min.cwd, tmp.path().join("./my-app"));
    assert_eq!(loaded_min.commdir, tmp.path().join("./comms"));
    assert_eq!(loaded_min.prompt.as_deref(), Some("audit auth"));

    // 5. Deriving name sanitizes spaces and falls back to `agent`.
    assert_eq!(
        derive_agent_name(Path::new("/tmp/my cool agent.yaml")),
        "my-cool-agent"
    );
    assert_eq!(derive_agent_name(Path::new("/tmp/---.yaml")), "agent");
}

#[test]
fn cli_project_new_feeds_directly_into_swarm_and_review_dry_run() {
    let tmp = TempDir::new("cli-project-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("demo-repo");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. `ai project new` requires a directory, and `ai project new .` creates `swarm.yaml` in `repo`
    //    with `name` derived from `demo-repo` (not `swarm`).
    let missing_dir = Command::new(bin)
        .env("HOME", &home)
        .current_dir(&repo)
        .args(["project", "new"])
        .output()
        .unwrap();
    assert!(!missing_dir.status.success());

    let new_out = Command::new(bin)
        .env("HOME", &home)
        .current_dir(&repo)
        .args(["project", "new", "."])
        .output()
        .unwrap();
    assert!(
        new_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    let project_yaml = repo.join(DEFAULT_PROJECT_FILENAME);
    assert!(project_yaml.is_file());
    assert!(String::from_utf8_lossy(&new_out.stdout).contains("Created project configuration"));
    assert_eq!(load_project(&project_yaml, &home).unwrap().name, "demo-repo");

    // Passing a regular file instead of a directory to `ai project new`, `ai swarm`, or `ai review` fails cleanly.
    let file_arg_new = Command::new(bin)
        .env("HOME", &home)
        .current_dir(&repo)
        .args(["project", "new", project_yaml.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!file_arg_new.status.success());
    assert!(String::from_utf8_lossy(&file_arg_new.stderr).contains("not a directory"));

    let file_arg_swarm = Command::new(bin)
        .env("HOME", &home)
        .current_dir(tmp.path())
        .args(["swarm", "--dry-run", project_yaml.to_str().unwrap(), "feature/demo"])
        .output()
        .unwrap();
    assert!(!file_arg_swarm.status.success());
    assert!(String::from_utf8_lossy(&file_arg_swarm.stderr).contains("not a directory"));

    let file_arg_review = Command::new(bin)
        .env("HOME", &home)
        .current_dir(tmp.path())
        .args(["review", "--dry-run", project_yaml.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!file_arg_review.status.success());
    assert!(String::from_utf8_lossy(&file_arg_review.stderr).contains("not a directory"));

    // Re-running without `--force` fails cleanly.
    let dup_out = Command::new(bin)
        .env("HOME", &home)
        .current_dir(&repo)
        .args(["project", "new", "."])
        .output()
        .unwrap();
    assert!(!dup_out.status.success());
    assert!(String::from_utf8_lossy(&dup_out.stderr).contains("already exists"));

    // 2a. Before `repo` is a git repository, `ai swarm` refuses to start.
    let non_git_swarm = Command::new(bin)
        .env("HOME", &home)
        .current_dir(tmp.path())
        .args(["swarm", "--dry-run", repo.to_str().unwrap(), "feature/demo"])
        .output()
        .unwrap();
    assert!(!non_git_swarm.status.success());
    assert!(
        String::from_utf8_lossy(&non_git_swarm.stderr).contains("not inside a git repository"),
        "expected git repo error, got: {}",
        String::from_utf8_lossy(&non_git_swarm.stderr)
    );

    // Initialize a git repo with an initial commit so `ai swarm` can coordinate via git branches/worktrees.
    let init_git = |args: &[&str]| {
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
    };
    init_git(&["init"]);
    init_git(&["config", "user.name", "Test User"]);
    init_git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "# demo\n").unwrap();
    init_git(&["add", "README.md"]);
    init_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

    // 2b. Running `ai swarm --dry-run <project.yaml>` from a DIFFERENT directory resolves
    //    `cwd: .` and `commdir: ./comms` relative to `project.yaml`'s directory, plans per-agent
    //    git worktree/branch coordination (`coder` + read-only `reviewer`), and routes comms through
    //    the containerized comms server instead of mounting `/comms` into agents.
    let canonical_repo = fs::canonicalize(&repo).unwrap();
    let swarm_dry = Command::new(bin)
        .env("HOME", &home)
        .current_dir(tmp.path())
        .args(["swarm", "--dry-run", repo.to_str().unwrap(), "feature/demo"])
        .output()
        .unwrap();
    assert!(
        swarm_dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&swarm_dry.stderr)
    );
    let swarm_stdout = String::from_utf8_lossy(&swarm_dry.stdout);
    let (comms_section, after_comms) = swarm_stdout
        .split_once("# Coordinator 'coordinator' [read-only]")
        .expect("expected comms server section before coordinator");
    let (coord_section, agents_section) = after_comms
        .split_once("# Worker role 'coder'")
        .expect("expected # Worker role 'coder' section after coordinator");
    assert!(comms_section.contains("# Swarm git repo:"));
    assert!(comms_section.contains("target branch: feature/demo"));
    assert!(comms_section.contains(".swarm/swarm.yaml on branch 'feature/demo'"));
    assert!(comms_section.contains("# Swarm limits: max_concurrent=2, max_total=6"));
    assert!(comms_section.contains("--network none"));
    assert!(comms_section.contains(&format!(
        "-v {}:/comms",
        canonical_repo.join("comms").display()
    )));
    assert!(comms_section.contains(":/run/isolate-comms"));

    // Coordinator runs read-only with comms socket, role env var, target branch, and communicated limits.
    assert!(!coord_section.contains(":/comms"));
    assert!(coord_section.contains(":/run/isolate-comms"));
    assert!(coord_section.contains("ISOLATE_AGENT_NAME=coordinator"));
    assert!(coord_section.contains("ISOLATE_SWARM_ROLE=coordinator"));
    assert!(coord_section.contains("ISOLATE_SWARM_TARGET_BRANCH=feature/demo"));
    assert!(coord_section.contains(DEFAULT_COORDINATOR_PROMPT));
    assert!(coord_section.contains(&format!(
        "-v {}:{}:ro",
        canonical_repo.display(),
        canonical_repo.display()
    )));
    assert!(coord_section.contains("Project Limits & Available Worker Roles"));
    assert!(coord_section.contains("programmatically enforced"));
    assert!(coord_section.contains(DEFAULT_PROJECT_PROMPT));

    // Worker role samples show writable coder worktree + read-only reviewer.
    assert!(!agents_section.contains(":/comms"));
    assert!(agents_section.contains(":/run/isolate-comms"));
    assert!(agents_section.contains("ISOLATE_COMMS_SOCKET=/run/isolate-comms/comms.sock"));
    assert!(agents_section.contains("ISOLATE_AGENT_NAME=coder-1"));
    assert!(agents_section.contains("ISOLATE_AGENT_NAME=reviewer-1"));
    assert!(agents_section.contains("ISOLATE_SWARM_BRANCH=swarm/"));
    assert!(agents_section.contains("GIT_AUTHOR_NAME=coder-1"));
    assert!(agents_section.contains("## Git Coordination"));
    assert!(agents_section.contains("# Worker role 'reviewer'"));
    assert!(agents_section.contains("[read-only]"));
    // Writable `coder` mounts the shared `.git` directory for its worktree.
    assert!(agents_section.contains(&format!(
        "-v {0}/.git:{0}/.git",
        canonical_repo.display()
    )));
    // Read-only `reviewer` mounts the repo read-only.
    assert!(agents_section.contains(&format!(
        "-v {}:{}:ro",
        canonical_repo.display(),
        canonical_repo.display()
    )));
    assert!(agents_section.contains(DEFAULT_PROJECT_PROMPT));

    // 3. Running `ai review --dry-run <dir>` prints the comms server and mounts `repo`
    //    read-only with `/run/isolate-comms` (never mounting `/comms` directly into the reviewer).
    let review_dry = Command::new(bin)
        .env("HOME", &home)
        .current_dir(tmp.path())
        .args(["review", "--dry-run", repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        review_dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&review_dry.stderr)
    );
    let review_stdout = String::from_utf8_lossy(&review_dry.stdout);
    let (rev_comms, rev_agent) = review_stdout
        .split_once("# Review agent 'demo-repo'")
        .expect("expected comms server + review agent sections");
    assert!(rev_comms.contains(&format!(
        "-v {}:/comms",
        canonical_repo.join("comms").display()
    )));
    assert!(!rev_agent.contains(":/comms"));
    assert!(rev_agent.contains(":/run/isolate-comms"));
    assert!(rev_agent.contains(&format!(
        "-v {}:{}:ro",
        canonical_repo.display(),
        canonical_repo.display()
    )));
    assert!(rev_agent.contains("ISOLATE_AGENT_NAME=demo-repo"));
}

#[test]
fn expands_agent_composition_instances_and_validates_errors() {
    let tmp = TempDir::new("expand-agents");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // 1. Multi-instance composition expands `count > 1` with `-1`, `-2` suffixes and combines prompts.
    let multi_yaml = tmp.path().join("team.yaml");
    fs::write(
        &multi_yaml,
        r#"
cwd: ./repo
commdir: ./comms
prompt: Build the widget service
agents:
  - name: coder
    count: 2
    prompt: Implement widget modules and unit tests.
  - name: reviewer
    count: 1
    readonly: true
    max_iterations: 4
    prompt: Review code for logic and security issues.
"#,
    )
    .unwrap();
    let loaded = load_project(&multi_yaml, &home).unwrap();
    let expanded = loaded.expand_agent_instances(None, None, None, 10).unwrap();
    assert_eq!(expanded.len(), 3);
    assert_eq!(expanded[0].name, "coder-1");
    assert_eq!(expanded[0].role, "coder");
    assert!(!expanded[0].readonly);
    assert_eq!(expanded[0].max_iterations, 10);
    assert!(expanded[0].prompt.contains("Build the widget service"));
    assert!(expanded[0]
        .prompt
        .contains("Implement widget modules and unit tests."));
    assert_eq!(expanded[1].name, "coder-2");
    assert_eq!(expanded[1].role, "coder");
    assert_eq!(expanded[2].name, "reviewer");
    assert!(expanded[2].readonly);
    assert_eq!(expanded[2].max_iterations, 4);

    // Passing `--name` on a multi-agent composition errors cleanly.
    let name_err = loaded
        .expand_agent_instances(None, None, Some("override"), 10)
        .unwrap_err();
    assert!(name_err.to_string().contains("--name"));

    // Passing an unsupported CLI command errors cleanly.
    let bad_cmd_err = loaded
        .expand_agent_instances(Some("bash"), None, None, 10)
        .unwrap_err();
    assert!(bad_cmd_err.to_string().contains("bash"));

    // 2. Duplicate expanded names (`coder` count 2 colliding with `coder-1`) are rejected.
    let dup_yaml = tmp.path().join("dup.yaml");
    fs::write(
        &dup_yaml,
        r#"
cwd: ./repo
commdir: ./comms
agents:
  - name: coder
    count: 2
    prompt: Build it.
  - name: coder-1
    count: 1
    prompt: Collides with first coder instance.
"#,
    )
    .unwrap();
    let dup_loaded = load_project(&dup_yaml, &home).unwrap();
    let dup_err = dup_loaded
        .expand_agent_instances(None, None, None, 5)
        .unwrap_err();
    assert!(dup_err.to_string().contains("duplicate agent instance name 'coder-1'"));

    // 3. `count: 0` is rejected.
    let zero_yaml = tmp.path().join("zero.yaml");
    fs::write(
        &zero_yaml,
        "cwd: ./repo\ncommdir: ./comms\nagents:\n  - name: coder\n    count: 0\n    prompt: hi\n",
    )
    .unwrap();
    let zero_loaded = load_project(&zero_yaml, &home).unwrap();
    assert!(zero_loaded
        .expand_agent_instances(None, None, None, 5)
        .unwrap_err()
        .to_string()
        .contains("count >= 1"));

    // 4. Empty `agents:` falls back to single-agent mode.
    let single_yaml = tmp.path().join("solo.yaml");
    fs::write(
        &single_yaml,
        "name: solo-bot\ncwd: ./repo\ncommdir: ./comms\nprompt: Ship it\n",
    )
    .unwrap();
    let solo = load_project(&single_yaml, &home).unwrap();
    let solo_expanded = solo
        .expand_agent_instances(None, None, Some("custom-solo"), 7)
        .unwrap();
    assert_eq!(solo_expanded.len(), 1);
    assert_eq!(solo_expanded[0].name, "custom-solo");
    assert_eq!(solo_expanded[0].command, "agy");
    assert_eq!(solo_expanded[0].prompt, "Ship it");
    assert_eq!(solo_expanded[0].max_iterations, 7);
}

#[test]
fn resolves_swarm_spec_limits_and_coordinator_config_and_validates_errors() {
    let tmp = TempDir::new("swarm-spec-limits");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // 1. Explicit limits, per-role max_concurrent alias & max_total, and custom coordinator config.
    let spec_yaml = tmp.path().join("full-swarm.yaml");
    fs::write(
        &spec_yaml,
        r#"
cwd: ./repo
commdir: ./comms
prompt: Ship feature Z
limits:
  max_concurrent_agents: 2
  max_total_agents: 5
coordinator:
  name: lead
  command: agy
  max_iterations: 15
  prompt: Prefer running coder before reviewer.
agents:
  - name: coder
    max_concurrent: 2
    max_total: 4
    max_iterations: 6
    prompt: Implement feature Z.
  - name: reviewer
    count: 1
    max_total: 2
    readonly: true
    max_iterations: 3
    prompt: Review feature Z.
"#,
    )
    .unwrap();

    let loaded = load_project(&spec_yaml, &home).unwrap();
    let spec = loaded.resolve_swarm_spec(None, None, None, 10, None).unwrap();
    assert_eq!(spec.project_goal.as_deref(), Some("Ship feature Z"));
    assert_eq!(spec.coordinator.name, "lead");
    assert_eq!(spec.coordinator.command, "agy");
    assert_eq!(spec.coordinator.max_iterations, 15);
    assert_eq!(
        spec.coordinator.prompt.as_deref(),
        Some("Prefer running coder before reviewer.")
    );
    assert_eq!(spec.limits.max_concurrent_agents, 2);
    assert_eq!(spec.limits.max_total_agents, Some(5));
    assert_eq!(spec.roles.len(), 2);
    assert_eq!(spec.roles[0].name, "coder");
    assert_eq!(spec.roles[0].max_concurrent, 2);
    assert_eq!(spec.roles[0].max_total, Some(4));
    assert_eq!(spec.roles[0].max_iterations, 6);
    assert!(!spec.roles[0].readonly);
    assert_eq!(spec.roles[1].name, "reviewer");
    assert_eq!(spec.roles[1].max_concurrent, 1);
    assert_eq!(spec.roles[1].max_total, Some(2));
    assert_eq!(spec.roles[1].max_iterations, 3);
    assert!(spec.roles[1].readonly);

    // CLI override for coordinator_max_iterations takes precedence over YAML.
    let cli_override = loaded
        .resolve_swarm_spec(None, None, None, 10, Some(8))
        .unwrap();
    assert_eq!(cli_override.coordinator.max_iterations, 8);

    // 2. Omitting `limits:` defaults `max_concurrent_agents` to sum of role counts and `max_total_agents` to None.
    let no_limits_yaml = tmp.path().join("no-limits.yaml");
    fs::write(
        &no_limits_yaml,
        r#"
cwd: ./repo
commdir: ./comms
agents:
  - name: coder
    count: 2
    prompt: Code
  - name: reviewer
    count: 1
    readonly: true
    prompt: Review
"#,
    )
    .unwrap();
    let no_limits = load_project(&no_limits_yaml, &home).unwrap();
    let no_limits_spec = no_limits
        .resolve_swarm_spec(None, None, None, 10, None)
        .unwrap();
    assert_eq!(no_limits_spec.coordinator.name, "coordinator");
    assert_eq!(no_limits_spec.limits.max_concurrent_agents, 3);
    assert_eq!(no_limits_spec.limits.max_total_agents, None);

    // 3. Invalid zero limits, duplicate role names, and coordinator name collisions are rejected.
    let zero_concurrent = tmp.path().join("zero-conc.yaml");
    fs::write(
        &zero_concurrent,
        "cwd: ./repo\ncommdir: ./comms\nlimits:\n  max_concurrent_agents: 0\nprompt: hi\n",
    )
    .unwrap();
    assert!(load_project(&zero_concurrent, &home).is_err());

    let zero_total = tmp.path().join("zero-total.yaml");
    fs::write(
        &zero_total,
        "cwd: ./repo\ncommdir: ./comms\nlimits:\n  max_total_agents: 0\nprompt: hi\n",
    )
    .unwrap();
    assert!(load_project(&zero_total, &home).is_err());

    let zero_role_total = tmp.path().join("zero-role-total.yaml");
    fs::write(
        &zero_role_total,
        "cwd: ./repo\ncommdir: ./comms\nagents:\n  - name: coder\n    max_total: 0\n    prompt: hi\n",
    )
    .unwrap();
    let zrt_loaded = load_project(&zero_role_total, &home).unwrap();
    assert!(zrt_loaded
        .resolve_swarm_spec(None, None, None, 10, None)
        .unwrap_err()
        .to_string()
        .contains("max_total >= 1"));

    let coord_collision = tmp.path().join("coord-collision.yaml");
    fs::write(
        &coord_collision,
        "cwd: ./repo\ncommdir: ./comms\nagents:\n  - name: coordinator\n    prompt: hi\n",
    )
    .unwrap();
    let col_loaded = load_project(&coord_collision, &home).unwrap();
    assert!(col_loaded
        .resolve_swarm_spec(None, None, None, 10, None)
        .unwrap_err()
        .to_string()
        .contains("collides with coordinator name"));

    let dup_role = tmp.path().join("dup-role.yaml");
    fs::write(
        &dup_role,
        "cwd: ./repo\ncommdir: ./comms\nagents:\n  - name: coder\n    prompt: a\n  - name: coder\n    prompt: b\n",
    )
    .unwrap();
    let dup_role_loaded = load_project(&dup_role, &home).unwrap();
    assert!(dup_role_loaded
        .resolve_swarm_spec(None, None, None, 10, None)
        .unwrap_err()
        .to_string()
        .contains("duplicate agent role name 'coder'"));
}

#[test]
fn project_model_inheritance_override_and_validation() {
    let tmp = TempDir::new("project-models");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let yaml = tmp.path().join("swarm.yaml");
    fs::write(
        &yaml,
        r#"
name: model-test
cwd: ./repo
commdir: ./comms
model: "  gemini-4-neon-high  "
prompt: Ship feature
coordinator:
  command: agy
  model: gemini-pro-orchestrator-neon
agents:
  - name: coder
    count: 2
    command: agy
    prompt: Write code
  - name: reviewer
    count: 1
    command: pi
    model: claude-sonnet-5-5-high
    readonly: true
    prompt: Review code
  - name: blank-override
    count: 1
    command: agy
    model: "   "
    prompt: Inherit top-level model
"#,
    )
    .unwrap();

    let loaded = load_project(&yaml, &home).unwrap();
    assert_eq!(loaded.model.as_deref(), Some("gemini-4-neon-high"));

    let spec = loaded.resolve_swarm_spec(None, None, None, 10, None).unwrap();
    assert_eq!(
        spec.coordinator.model.as_deref(),
        Some("gemini-pro-orchestrator-neon")
    );
    assert_eq!(spec.roles.len(), 3);
    assert_eq!(spec.roles[0].model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(
        spec.roles[1].model.as_deref(),
        Some("claude-sonnet-5-5-high")
    );
    assert_eq!(spec.roles[2].model.as_deref(), Some("gemini-4-neon-high"));

    let instances = loaded.expand_agent_instances(None, None, None, 10).unwrap();
    assert_eq!(instances.len(), 4);
    assert_eq!(instances[0].model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(instances[1].model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(instances[2].model.as_deref(), Some("claude-sonnet-5-5-high"));
    assert_eq!(instances[3].model.as_deref(), Some("gemini-4-neon-high"));

    // Command arg generation prepends --model for agy and pi when set, omits when None/blank.
    let agy_args = ai::swarm::build_agent_command_args_with_model(
        "agy",
        Some(" gemini-4-neon-high "),
        "hello",
    )
    .unwrap();
    assert_eq!(
        agy_args,
        vec![
            "--model",
            "gemini-4-neon-high",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--print",
            "hello",
        ]
    );
    let pi_args = ai::swarm::build_agent_command_args_with_model(
        "pi",
        Some("claude-sonnet-5-5-high"),
        "hello",
    )
    .unwrap();
    assert_eq!(
        pi_args,
        vec![
            "--model",
            "claude-sonnet-5-5-high",
            "--mode",
            "json",
            "--no-session",
            "--print",
            "hello",
        ]
    );
    let no_model_args =
        ai::swarm::build_agent_command_args_with_model("agy", Some("   "), "hello").unwrap();
    assert!(!no_model_args.iter().any(|a| a == "--model"));

    // Leading '-' and control characters are rejected everywhere.
    let bad_flag = tmp.path().join("bad-flag.yaml");
    fs::write(
        &bad_flag,
        "cwd: ./repo\ncommdir: ./comms\nmodel: --bogus\nprompt: hi\n",
    )
    .unwrap();
    let err = load_project(&bad_flag, &home).unwrap_err();
    assert!(format!("{err:#}").contains("cannot start with '-'"));

    let bad_coord = tmp.path().join("bad-coord.yaml");
    fs::write(
        &bad_coord,
        "cwd: ./repo\ncommdir: ./comms\ncoordinator:\n  model: -x\nprompt: hi\n",
    )
    .unwrap();
    assert!(load_project(&bad_coord, &home)
        .unwrap_err()
        .to_string()
        .contains("coordinator.model"));

    let bad_role = tmp.path().join("bad-role.yaml");
    fs::write(
        &bad_role,
        "cwd: ./repo\ncommdir: ./comms\nagents:\n  - name: coder\n    model: \"bad\\nmodel\"\n    prompt: hi\n",
    )
    .unwrap();
    let err = load_project(&bad_role, &home).unwrap_err();
    assert!(format!("{err:#}").contains("cannot contain control characters"));

    assert!(ai::swarm::build_agent_command_args_with_model("agy", Some("-m"), "hi").is_err());
}
