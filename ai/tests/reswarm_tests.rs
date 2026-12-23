use ai::isolate::image::ISOLATE_COMMS_SERVER_SCRIPT;
use ai::swarm::git::{
    collect_swarm_project_history, commit_swarm_project_yaml, ensure_git_repository,
    SWARM_PROJECT_REL_PATH,
};
use ai::usage::SwarmTokenReport;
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
            "reswarm-test-{prefix}-{nanos}-{}",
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

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_git_repo(dir: &Path) {
    git_in(dir, &["init"]);
    git_in(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git_in(dir, &["config", "user.name", "Test User"]);
    git_in(dir, &["config", "user.email", "test@example.com"]);
    fs::write(dir.join("README.md"), "# starter repo\n").unwrap();
    git_in(dir, &["add", "README.md"]);
    git_in(
        dir,
        &["-c", "commit.gpgsign=false", "commit", "-m", "initial commit"],
    );
}

#[test]
fn commit_swarm_project_yaml_creates_updates_deduplicates_and_guards_checked_out_branch() {
    let tmp = TempDir::new("commit-project");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    init_git_repo(&repo_dir);

    // Even if `.gitignore` ignores `.swarm/`, `.swarm/project.yaml` must still be committed.
    fs::write(repo_dir.join(".gitignore"), ".swarm/\n").unwrap();
    git_in(&repo_dir, &["add", ".gitignore"]);
    git_in(
        &repo_dir,
        &["-c", "commit.gpgsign=false", "commit", "-m", "add gitignore"],
    );

    let repo = ensure_git_repository(&repo_dir).unwrap();
    let yaml_v1 = "# preserved comment v1\ncwd: .\ncommdir: ./comms\nprompt: build v1\n";

    // 1. Creates a new branch from HEAD and commits verbatim YAML to `.swarm/swarm.yaml`
    //    without touching host working tree on `main`.
    let c1 = commit_swarm_project_yaml(&repo, "feature/pr-1", yaml_v1, None).unwrap();
    assert!(c1.branch_created);
    assert!(c1.committed);
    assert_eq!(c1.previous_head, repo.base_head);
    assert_ne!(c1.commit_sha, repo.base_head);
    assert_eq!(
        git_in(&repo_dir, &["show", "feature/pr-1:.swarm/swarm.yaml"]),
        yaml_v1
    );
    assert!(!repo_dir.join(SWARM_PROJECT_REL_PATH).exists());

    // 2. Re-committing identical YAML onto the same branch is a clean no-op (no empty commit).
    let c1_dup = commit_swarm_project_yaml(&repo, "feature/pr-1", yaml_v1, None).unwrap();
    assert!(!c1_dup.branch_created);
    assert!(!c1_dup.committed);
    assert_eq!(c1_dup.commit_sha, c1.commit_sha);

    // 3. Committing updated YAML onto the existing branch advances it cleanly.
    let yaml_v2 = "# preserved comment v2\ncwd: .\ncommdir: ./comms\nprompt: build v2\n";
    let c2 = commit_swarm_project_yaml(&repo, "feature/pr-1", yaml_v2, None).unwrap();
    assert!(!c2.branch_created);
    assert!(c2.committed);
    assert_eq!(c2.previous_head, c1.commit_sha);
    assert_eq!(
        git_in(&repo_dir, &["show", "feature/pr-1:.swarm/swarm.yaml"]),
        yaml_v2
    );

    // 4. Committing onto the currently checked-out branch fast-forwards the worktree when clean,
    //    and refuses when tracked files are dirty.
    git_in(&repo_dir, &["checkout", "feature/pr-1"]);
    assert_eq!(
        fs::read_to_string(repo_dir.join(SWARM_PROJECT_REL_PATH)).unwrap(),
        yaml_v2
    );

    let yaml_v3 = "# preserved comment v3\ncwd: .\ncommdir: ./comms\nprompt: build v3\n";
    let repo_on_feat = ensure_git_repository(&repo_dir).unwrap();
    let c3 = commit_swarm_project_yaml(&repo_on_feat, "feature/pr-1", yaml_v3, None).unwrap();
    assert!(!c3.branch_created);
    assert!(c3.committed);
    assert_eq!(
        fs::read_to_string(repo_dir.join(SWARM_PROJECT_REL_PATH)).unwrap(),
        yaml_v3
    );

    // Dirty tracked file blocks committing onto checked-out branch.
    fs::write(repo_dir.join("README.md"), "# dirty\n").unwrap();
    let dirty_err = commit_swarm_project_yaml(
        &ensure_git_repository(&repo_dir).unwrap(),
        "feature/pr-1",
        "cwd: .\ncommdir: ./comms\nprompt: v4\n",
        None,
    )
    .unwrap_err();
    assert!(dirty_err.to_string().contains("uncommitted changes"));
}

#[test]
fn collect_swarm_project_history_handles_merges_squash_merges_deletions_and_root_commits() {
    let tmp = TempDir::new("history");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    init_git_repo(&repo_dir);
    let base_sha = git_in(&repo_dir, &["rev-parse", "HEAD"]).trim().to_string();

    // Empty history errors clearly.
    let empty_err = collect_swarm_project_history(&repo_dir, "main").unwrap_err();
    assert!(empty_err.to_string().contains("no history found"));

    // PR #1: normal `--no-ff` merge commit.
    let yaml_v1 = "cwd: .\ncommdir: ./comms\nprompt: v1\n";
    git_in(&repo_dir, &["checkout", "-b", "pr-1"]);
    fs::create_dir_all(repo_dir.join(".swarm")).unwrap();
    fs::write(repo_dir.join(SWARM_PROJECT_REL_PATH), yaml_v1).unwrap();
    git_in(&repo_dir, &["add", SWARM_PROJECT_REL_PATH]);
    git_in(
        &repo_dir,
        &["-c", "commit.gpgsign=false", "commit", "-m", "swarm: v1"],
    );
    fs::write(repo_dir.join("a.txt"), "v1\n").unwrap();
    git_in(&repo_dir, &["add", "a.txt"]);
    git_in(
        &repo_dir,
        &["-c", "commit.gpgsign=false", "commit", "-m", "feat: a"],
    );
    git_in(&repo_dir, &["checkout", "main"]);
    git_in(
        &repo_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-m",
            "Merge PR #1",
            "pr-1",
        ],
    );

    // PR #2: squash merge commit on main.
    let yaml_v2 = "cwd: .\ncommdir: ./comms\nprompt: v2\n";
    fs::write(repo_dir.join(SWARM_PROJECT_REL_PATH), yaml_v2).unwrap();
    fs::write(repo_dir.join("b.txt"), "v2\n").unwrap();
    git_in(&repo_dir, &["add", SWARM_PROJECT_REL_PATH, "b.txt"]);
    git_in(
        &repo_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "feat: PR #2 (#2)",
        ],
    );

    // Deletion commit followed by re-add (v3).
    git_in(&repo_dir, &["rm", SWARM_PROJECT_REL_PATH]);
    git_in(
        &repo_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "chore: remove temp project file",
        ],
    );
    let yaml_v3 = "cwd: .\ncommdir: ./comms\nprompt: v3\n";
    fs::create_dir_all(repo_dir.join(".swarm")).unwrap();
    fs::write(repo_dir.join(SWARM_PROJECT_REL_PATH), yaml_v3).unwrap();
    git_in(&repo_dir, &["add", SWARM_PROJECT_REL_PATH]);
    git_in(
        &repo_dir,
        &["-c", "commit.gpgsign=false", "commit", "-m", "swarm: v3"],
    );

    let history = collect_swarm_project_history(&repo_dir, "main").unwrap();
    assert_eq!(history.default_base_commit.as_deref(), Some(base_sha.as_str()));
    assert_eq!(history.entries.len(), 3);
    assert_eq!(history.entries[0].yaml_content, yaml_v1);
    assert_eq!(history.entries[1].yaml_content, yaml_v2);
    assert_eq!(history.entries[2].yaml_content, yaml_v3);

    // Repo where `.swarm/project.yaml` was added in the root commit has `default_base_commit == None`.
    let root_repo = tmp.path().join("root-repo");
    fs::create_dir_all(root_repo.join(".swarm")).unwrap();
    git_in(&root_repo, &["init"]);
    git_in(&root_repo, &["config", "user.name", "Test User"]);
    git_in(&root_repo, &["config", "user.email", "test@example.com"]);
    fs::write(root_repo.join(SWARM_PROJECT_REL_PATH), yaml_v1).unwrap();
    git_in(&root_repo, &["add", SWARM_PROJECT_REL_PATH]);
    git_in(
        &root_repo,
        &["-c", "commit.gpgsign=false", "commit", "-m", "root swarm"],
    );
    let root_history = collect_swarm_project_history(&root_repo, "HEAD").unwrap();
    assert!(root_history.default_base_commit.is_none());
    assert_eq!(root_history.entries.len(), 1);
    assert_eq!(root_history.entries[0].yaml_content, yaml_v1);
}

#[test]
fn cli_swarm_and_reswarm_e2e_commits_project_yaml_and_replays_in_repo_and_fresh_dest() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("e2e-swarm-reswarm");
    let home = tmp.path().join("home");
    let repo_dir = tmp.path().join("repo");
    let comm_dir = tmp.path().join("comms");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("server.js");
    let observe_log = tmp.path().join("observe.log");
    let coord_state_dir = tmp.path().join("coord-state");

    fs::create_dir_all(&repo_dir).unwrap();
    init_git_repo(&repo_dir);
    let initial_head = git_in(&repo_dir, &["rev-parse", "HEAD"]).trim().to_string();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::create_dir_all(&coord_state_dir).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(&server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    let proj_v1_dir = tmp.path().join("proj-v1");
    fs::create_dir_all(&proj_v1_dir).unwrap();
    let proj_v1 = proj_v1_dir.join("swarm.yaml");
    let proj_v1_content = format!(
        r#"# Project spec version 1
cwd: {}
commdir: {}
prompt: STEP_ONE_BUILD_CORE
limits:
  max_concurrent_agents: 1
  max_total_agents: 2
coordinator:
  name: lead
  max_iterations: 4
agents:
  - name: coder
    count: 1
    prompt: Build core artifact
"#,
        repo_dir.display(),
        comm_dir.display()
    );
    fs::write(&proj_v1, &proj_v1_content).unwrap();

    let proj_v2_dir = tmp.path().join("proj-v2");
    fs::create_dir_all(&proj_v2_dir).unwrap();
    let proj_v2 = proj_v2_dir.join("swarm.yaml");
    let proj_v2_content = format!(
        r#"# Project spec version 2
cwd: {}
commdir: {}
prompt: STEP_TWO_BUILD_EXTENSION
limits:
  max_concurrent_agents: 1
  max_total_agents: 2
coordinator:
  name: lead
  max_iterations: 4
agents:
  - name: coder
    count: 1
    prompt: Build extension on top of core
"#,
        repo_dir.display(),
        comm_dir.display()
    );
    fs::write(&proj_v2, &proj_v2_content).unwrap();

    // Fake docker script that:
    // - Verifies `.swarm/project.yaml` already exists in BOTH coordinator's read-only workdir
    //   and worker's writable workdir before any work begins.
    // - Records what files are visible in each container so we can prove in-repo `reswarm`
    //   never leaks finished files from `main` into step 1!
    // - In step 1 (`STEP_ONE_BUILD_CORE`), creates `core.txt`.
    // - In step 2 (`STEP_TWO_BUILD_EXTENSION`), asserts `core.txt` already exists and creates `ext.txt`.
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
    swarm_base=""
    author_name=""
    author_email=""
    workdir=""
    prompt_arg=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "-v" ]; then
            case "$arg" in
                *:/comms) host_comms="${{arg%:/comms}}" ;;
                *:/run/isolate-comms) host_sock="${{arg%:/run/isolate-comms}}" ;;
            esac
        elif [ "$prev" = "-w" ]; then
            workdir="$arg"
        elif [ "$prev" = "--print" ]; then
            prompt_arg="$arg"
        elif [ "$prev" = "-e" ]; then
            case "$arg" in
                ISOLATE_AGENT_NAME=*) agent_name="${{arg#ISOLATE_AGENT_NAME=}}" ;;
                ISOLATE_SWARM_ROLE=*) swarm_role="${{arg#ISOLATE_SWARM_ROLE=}}" ;;
                ISOLATE_SWARM_BRANCH=*) swarm_branch="${{arg#ISOLATE_SWARM_BRANCH=}}" ;;
                ISOLATE_SWARM_BASE=*) swarm_base="${{arg#ISOLATE_SWARM_BASE=}}" ;;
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

    has_proj="no"
    [ -f "$workdir/.swarm/swarm.yaml" ] && has_proj="yes"
    has_core="no"
    [ -f "$workdir/core.txt" ] && has_core="yes"
    has_ext="no"
    [ -f "$workdir/ext.txt" ] && has_ext="yes"

    step_tag="unknown"
    case "$prompt_arg" in
        *STEP_ONE_BUILD_CORE*) step_tag="step1" ;;
        *STEP_TWO_BUILD_EXTENSION*) step_tag="step2" ;;
    esac

    printf '%s:%s:%s:proj=%s:core=%s:ext=%s\n' "${{TEST_PHASE:-run}}" "$step_tag" "${{swarm_role:-worker}}" "$has_proj" "$has_core" "$has_ext" >> {observe_log}

    if [ "$swarm_role" = "coordinator" ]; then
        turn_file="{coord_state}/${{TEST_PHASE:-run}}-${{swarm_base}}.turn"
        if [ ! -f "$turn_file" ]; then
            echo 1 > "$turn_file"
            cat <<'EOF'
{{"event":"result","result":{{"conversation_id":"coord-1","status":"SUCCESS","response":"<ai_coordinator_status><done>false</done><summary>Start coder</summary><actions>\n- action: start\n  role: coder\n  name: coder-1\n</actions><wait>all</wait></ai_coordinator_status>","usage":{{"input_tokens":50,"output_tokens":10,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":60}}}}}}
EOF
        else
            cat <<'EOF'
{{"event":"result","result":{{"conversation_id":"coord-2","status":"SUCCESS","response":"<ai_coordinator_status><done>true</done><summary>Done</summary><actions>[]</actions></ai_coordinator_status>","usage":{{"input_tokens":40,"output_tokens":10,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":50}}}}}}
EOF
        fi
        exit 0
    fi

    if [ "$has_proj" != "yes" ]; then
        echo "ERROR: .swarm/project.yaml missing in worker workdir" >&2
        exit 2
    fi

    if [ "$step_tag" = "step1" ]; then
        if [ "$has_core" = "yes" ] || [ "$has_ext" = "yes" ]; then
            echo "ERROR: step1 saw leaked files core=$has_core ext=$has_ext" >&2
            exit 3
        fi
        printf 'core v1 built\n' > "$workdir/core.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add core.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat: build core" >/dev/null
    elif [ "$step_tag" = "step2" ]; then
        if [ "$has_core" != "yes" ]; then
            echo "ERROR: step2 expected core.txt from step1" >&2
            exit 4
        fi
        printf 'extension v2 built on top of core\n' > "$workdir/ext.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add ext.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat: build extension" >/dev/null
    else
        echo "ERROR: unrecognized prompt step" >&2
        exit 5
    fi

    cat <<'EOF'
{{"event":"result","result":{{"conversation_id":"worker-1","status":"SUCCESS","response":"<ai_agent_status><done>true</done><summary>Implemented step</summary><commit_message>feat: step done</commit_message></ai_agent_status>","usage":{{"input_tokens":100,"output_tokens":20,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":120}}}}}}
EOF
    exit 0
fi
exit 1
"#,
        server_js = server_js.display(),
        observe_log = observe_log.display(),
        coord_state = coord_state_dir.display(),
    );
    fs::write(&fake_docker, script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{}", fake_bin.display(), existing_path);
    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Swarm #1 on branch `pr-1`: commits `.swarm/swarm.yaml` v1 first, then merges `core.txt`.
    let s1 = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "orig1")
        .args(["swarm", "--no-prompt", proj_v1_dir.to_str().unwrap(), "pr-1"])
        .output()
        .unwrap();
    assert!(
        s1.status.success(),
        "swarm 1 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&s1.stdout),
        String::from_utf8_lossy(&s1.stderr)
    );
    assert!(String::from_utf8_lossy(&s1.stdout).contains("ready for a PR"));
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-1:.swarm/swarm.yaml"]),
        proj_v1_content
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-1:core.txt"]).trim(),
        "core v1 built"
    );
    // First commit on `pr-1` after initial_head must be `.swarm/project.yaml`, before worker's commit!
    let pr1_commits: Vec<String> = git_in(
        &repo_dir,
        &["rev-list", "--reverse", &format!("{initial_head}..pr-1")],
    )
    .lines()
    .map(str::to_string)
    .collect();
    assert_eq!(pr1_commits.len(), 2, "expected project commit + worker commit on pr-1");
    assert_eq!(
        git_in(
            &repo_dir,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &pr1_commits[0]]
        )
        .trim(),
        SWARM_PROJECT_REL_PATH
    );

    // Simulate merging PR #1 into `main`.
    git_in(
        &repo_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-m",
            "Merge PR #1",
            "pr-1",
        ],
    );

    // 2. Swarm #2 on branch `pr-2`: commits `.swarm/swarm.yaml` v2 first, then merges `ext.txt`.
    let s2 = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "orig2")
        .args(["swarm", "--no-prompt", proj_v2_dir.to_str().unwrap(), "pr-2"])
        .output()
        .unwrap();
    assert!(
        s2.status.success(),
        "swarm 2 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&s2.stdout),
        String::from_utf8_lossy(&s2.stderr)
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-2:.swarm/swarm.yaml"]),
        proj_v2_content
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-2:ext.txt"]).trim(),
        "extension v2 built on top of core"
    );

    // Simulate merging PR #2 into `main`.
    git_in(
        &repo_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-m",
            "Merge PR #2",
            "pr-2",
        ],
    );

    // 3. `ai reswarm --dry-run` inspects history without creating the branch.
    let dry = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "reswarm",
            "--dry-run",
            "--source",
            repo_dir.to_str().unwrap(),
            "recreated-in-repo",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "reswarm dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_stdout.contains("# Historical .swarm/swarm.yaml steps: 2"));
    assert!(dry_stdout.contains("STEP_ONE_BUILD_CORE"));
    assert!(dry_stdout.contains("STEP_TWO_BUILD_EXTENSION"));
    assert!(git_in(&repo_dir, &["branch", "--list", "recreated-in-repo"])
        .trim()
        .is_empty());

    // 4. In-repo `ai reswarm recreated-in-repo` replays both historical `.swarm/project.yaml`
    //    commits starting from `initial_head` while host repo remains checked out on `main`!
    let reswarm_report = tmp.path().join("reswarm-tokens.json");
    let reswarm_in_repo = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "reswarm-in-repo")
        .args([
            "reswarm",
            "--source",
            repo_dir.to_str().unwrap(),
            "--no-prompt",
            "--token-report",
            reswarm_report.to_str().unwrap(),
            "recreated-in-repo",
        ])
        .output()
        .unwrap();
    assert!(
        reswarm_in_repo.status.success(),
        "in-repo reswarm failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&reswarm_in_repo.stdout),
        String::from_utf8_lossy(&reswarm_in_repo.stderr)
    );
    let in_repo_stdout = String::from_utf8_lossy(&reswarm_in_repo.stdout);
    assert!(in_repo_stdout.contains("=== Reswarm Completed (2 steps replayed onto 'recreated-in-repo') ==="));

    // Verify recreated branch has starter README + both recreated artifacts + full `.swarm/project.yaml` history!
    assert_eq!(
        git_in(&repo_dir, &["show", "recreated-in-repo:README.md"]).trim(),
        "# starter repo"
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "recreated-in-repo:core.txt"]).trim(),
        "core v1 built"
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "recreated-in-repo:ext.txt"]).trim(),
        "extension v2 built on top of core"
    );
    let replayed_history = collect_swarm_project_history(&repo_dir, "recreated-in-repo").unwrap();
    assert_eq!(replayed_history.entries.len(), 2);
    assert_eq!(replayed_history.entries[0].yaml_content, proj_v1_content);
    assert_eq!(replayed_history.entries[1].yaml_content, proj_v2_content);
    assert_eq!(
        replayed_history.default_base_commit.as_deref(),
        Some(initial_head.as_str())
    );

    // Verify combined token report across both steps (2 * (60 + 120 + 50) = 460 total tokens, 6 invocations).
    let report: SwarmTokenReport =
        serde_json::from_str(&fs::read_to_string(&reswarm_report).unwrap()).unwrap();
    assert_eq!(report.total.invocations, 6);
    assert_eq!(report.total.usage.total_tokens, 460);

    // Verify that during in-repo reswarm step 1, BOTH coordinator and worker saw `.swarm/project.yaml`
    // and did NOT see `core.txt` or `ext.txt` leaked from host `main`!
    let obs = fs::read_to_string(&observe_log).unwrap();
    assert!(
        obs.contains("reswarm-in-repo:step1:coordinator:proj=yes:core=no:ext=no"),
        "coordinator should see clean step1 snapshot with .swarm/project.yaml and no leaked files:\n{obs}"
    );
    assert!(
        obs.contains("reswarm-in-repo:step1:worker:proj=yes:core=no:ext=no"),
        "worker should see clean step1 snapshot:\n{obs}"
    );
    assert!(
        obs.contains("reswarm-in-repo:step2:coordinator:proj=yes:core=yes:ext=no"),
        "coordinator should see step1's core.txt during step2:\n{obs}"
    );

    // Re-running `ai reswarm` on an existing branch name errors cleanly.
    let dup_branch = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "reswarm",
            "--source",
            repo_dir.to_str().unwrap(),
            "recreated-in-repo",
        ])
        .output()
        .unwrap();
    assert!(!dup_branch.status.success());
    assert!(String::from_utf8_lossy(&dup_branch.stderr).contains("already exists"));

    // 5. Fresh-repo `ai reswarm --dest <DIR>` recreates the software into an independent git repo!
    let fresh_dest = tmp.path().join("fresh-recreated");
    let fresh_comms = tmp.path().join("fresh-comms");
    let reswarm_dest = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "reswarm-dest")
        .args([
            "reswarm",
            "--source",
            repo_dir.to_str().unwrap(),
            "--dest",
            fresh_dest.to_str().unwrap(),
            "--commdir",
            fresh_comms.to_str().unwrap(),
            "--no-prompt",
            "main",
        ])
        .output()
        .unwrap();
    assert!(
        reswarm_dest.status.success(),
        "dest reswarm failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&reswarm_dest.stdout),
        String::from_utf8_lossy(&reswarm_dest.stderr)
    );
    assert_eq!(
        fs::read_to_string(fresh_dest.join("README.md")).unwrap().trim(),
        "# starter repo"
    );
    assert_eq!(
        fs::read_to_string(fresh_dest.join("core.txt")).unwrap().trim(),
        "core v1 built"
    );
    assert_eq!(
        fs::read_to_string(fresh_dest.join("ext.txt")).unwrap().trim(),
        "extension v2 built on top of core"
    );
    assert_eq!(
        fs::read_to_string(fresh_dest.join(SWARM_PROJECT_REL_PATH)).unwrap(),
        proj_v2_content
    );
    let dest_history = collect_swarm_project_history(&fresh_dest, "main").unwrap();
    assert_eq!(dest_history.entries.len(), 2);
    assert_eq!(dest_history.entries[0].yaml_content, proj_v1_content);
    assert_eq!(dest_history.entries[1].yaml_content, proj_v2_content);
    // Original commit SHAs from `repo_dir` must NOT exist in the independent `--dest` repo.
    let orig_check = Command::new("git")
        .arg("-C")
        .arg(&fresh_dest)
        .args(["cat-file", "-e", &format!("{initial_head}^{{commit}}")])
        .output()
        .unwrap();
    assert!(
        !orig_check.status.success(),
        "fresh --dest repo should have its own independent git history"
    );

    // Non-empty `--dest` fails cleanly.
    let non_empty_err = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "reswarm",
            "--source",
            repo_dir.to_str().unwrap(),
            "--dest",
            fresh_dest.to_str().unwrap(),
            "main",
        ])
        .output()
        .unwrap();
    assert!(!non_empty_err.status.success());
    assert!(String::from_utf8_lossy(&non_empty_err.stderr).contains("not empty"));

    // 6. Running a second `ai swarm` directly onto an ALREADY EXISTING branch (`pr-1`) commits
    //    the updated `.swarm/swarm.yaml` on top of `pr-1` and merges the new work onto it.
    let s_existing = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "existing-branch")
        .args(["swarm", "--no-prompt", proj_v2_dir.to_str().unwrap(), "pr-1"])
        .output()
        .unwrap();
    assert!(
        s_existing.status.success(),
        "swarm on existing branch failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&s_existing.stdout),
        String::from_utf8_lossy(&s_existing.stderr)
    );
    assert!(String::from_utf8_lossy(&s_existing.stdout)
        .contains("=== Swarm Git Merge (target: pr-1, updated) ==="));
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-1:.swarm/swarm.yaml"]),
        proj_v2_content
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-1:core.txt"]).trim(),
        "core v1 built"
    );
    assert_eq!(
        git_in(&repo_dir, &["show", "pr-1:ext.txt"]).trim(),
        "extension v2 built on top of core"
    );

    // 7. In-repo `ai reswarm` on a repo whose earliest `.swarm/project.yaml` is a root commit
    //    creates a clean empty orphan base commit without touching the current working tree.
    let root_repo = tmp.path().join("root-only-repo");
    fs::create_dir_all(root_repo.join(".swarm")).unwrap();
    git_in(&root_repo, &["init"]);
    git_in(&root_repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git_in(&root_repo, &["config", "user.name", "Test User"]);
    git_in(&root_repo, &["config", "user.email", "test@example.com"]);
    fs::write(root_repo.join(SWARM_PROJECT_REL_PATH), &proj_v1_content).unwrap();
    git_in(&root_repo, &["add", SWARM_PROJECT_REL_PATH]);
    git_in(
        &root_repo,
        &["-c", "commit.gpgsign=false", "commit", "-m", "root project"],
    );
    let root_reswarm = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .env("TEST_PHASE", "root-orphan")
        .args([
            "reswarm",
            "--source",
            root_repo.to_str().unwrap(),
            "--no-prompt",
            "recreated-orphan",
        ])
        .output()
        .unwrap();
    assert!(
        root_reswarm.status.success(),
        "orphan reswarm failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&root_reswarm.stdout),
        String::from_utf8_lossy(&root_reswarm.stderr)
    );
    assert_eq!(
        git_in(&root_repo, &["show", "recreated-orphan:core.txt"]).trim(),
        "core v1 built"
    );
    assert_eq!(
        git_in(&root_repo, &["show", "recreated-orphan:.swarm/swarm.yaml"]),
        proj_v1_content
    );
}
