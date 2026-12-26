use ai::isolate::config::{Config, DEFAULT_CONFIG_YAML};
use ai::isolate::image::ISOLATE_COMMS_SERVER_SCRIPT;
use ai::isolate::runner::{HostContext, InvocationOverrides, RunOutput};
use ai::review::{format_review_report, run_review_loop_with_log, ReviewOptions};
use ai::swarm::git::{ReviewContextInspector, ReviewGitContext, ReviewScope, WorktreeInspector, WorktreeSnapshot};
use ai::swarm::{build_agent_command_args, run_agent_loop_with_log, AgentOptions};
use ai::usage::{
    parse_agy_output, AgyStreamParser, InvocationOutcomeStatus, SwarmTokenReport, TokenUsage,
    TokenUsageTracker,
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
            "usage-test-{prefix}-{nanos}-{}",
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
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(dir.join("shared.txt"), "base line\n").unwrap();
    run_git(&["add", "shared.txt"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "initial commit"]);
}

fn make_ctx(tmp: &Path) -> (HostContext, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(bin_dir.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
    env_vars.insert("TERM".to_string(), "xterm-256color".to_string());

    let ctx = HostContext {
        uid: 1000,
        gid: 1000,
        home: home.clone(),
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty: false,
        path_env: Some(bin_dir.into_os_string()),
        env_vars,
        host_non_private_ips: Vec::new(),
        kvm_gid: None,
    };
    (ctx, home)
}

struct EmptyWorktreeInspector;
impl WorktreeInspector for EmptyWorktreeInspector {
    fn snapshot(&self, _cwd: &Path) -> WorktreeSnapshot {
        WorktreeSnapshot::default()
    }
}

struct StaticReviewInspector(ReviewGitContext);
impl ReviewContextInspector for StaticReviewInspector {
    fn inspect(&self, _cwd: &Path, _base_ref: Option<&str>) -> Result<ReviewGitContext> {
        Ok(self.0.clone())
    }
}

fn make_stream_json(conv_id: &str, response: &str, usage: TokenUsage) -> String {
    let init = serde_json::json!({
        "event": "init",
        "conversation_id": conv_id,
        "init": { "cwd": "/work" }
    });
    let step = serde_json::json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": conv_id,
            "step_index": 1,
            "state": "DONE",
            "step_type": "agent_response",
            "text_delta": response,
            "usage": usage,
        }
    });
    let result = serde_json::json!({
        "event": "result",
        "result": {
            "conversation_id": conv_id,
            "status": "SUCCESS",
            "response": response,
            "duration_seconds": 1.25,
            "num_turns": 1,
            "usage": usage,
        }
    });
    format!("{init}\n{step}\n{result}\n")
}

#[test]
fn build_agent_command_args_requests_stream_json_from_agy() {
    let args = build_agent_command_args("agy", "do task").unwrap();
    assert_eq!(
        args,
        vec![
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--print",
            "do task",
        ]
    );
}

#[test]
fn agy_stream_parser_streams_deltas_and_extracts_usage_from_stream_json() {
    let lines = [
        r#"{"event":"init","conversation_id":"conv-123","init":{"cwd":"/repo"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":0,"state":"DONE","step_type":"user_input"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":1000,"output_tokens":50,"thinking_tokens":20,"cache_read_tokens":0,"total_tokens":1050}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"Line one\nLine "}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"two\n","usage":{"input_tokens":400,"output_tokens":30,"thinking_tokens":10,"cache_read_tokens":900,"total_tokens":430}}}"#,
        r#"{"event":"result","result":{"conversation_id":"conv-123","status":"SUCCESS","response":"Line one\nLine two\n","duration_seconds":2.5,"num_turns":1,"usage":{"input_tokens":1400,"output_tokens":80,"thinking_tokens":30,"cache_read_tokens":900,"total_tokens":1480}}}"#,
    ];

    let mut parser = AgyStreamParser::new();
    let mut streamed = Vec::new();
    for line in &lines {
        parser.push_line(line, |t| streamed.push(t.to_string()));
    }
    let raw = lines.join("\n");
    let out = parser.finish(&raw, |t| streamed.push(t.to_string()));

    assert_eq!(streamed, vec!["Line one", "Line two"]);
    assert_eq!(out.text, "Line one\nLine two\n");
    assert_eq!(out.conversation_id.as_deref(), Some("conv-123"));
    assert_eq!(out.duration_seconds, Some(2.5));
    assert_eq!(out.num_turns, Some(1));
    assert_eq!(
        out.usage,
        Some(TokenUsage {
            input_tokens: 1400,
            output_tokens: 80,
            thinking_tokens: 30,
            cache_read_tokens: 900,
            total_tokens: 1480,
        })
    );
}

#[test]
fn agy_stream_parser_falls_back_to_step_usage_on_interruption_and_supports_json_and_plain_text() {
    // 1. Interrupted stream-json without `result` event sums unique step_index usages.
    let interrupted = concat!(
        r#"{"event":"init","conversation_id":"conv-cut"}"#,
        "\n",
        r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","usage":{"input_tokens":500,"output_tokens":10}}}"#,
        "\n",
        r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"step1\n","usage":{"input_tokens":500,"output_tokens":25,"thinking_tokens":10,"cache_read_tokens":0,"total_tokens":525}}}"#,
        "\n",
        r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"step2","usage":{"input_tokens":200,"output_tokens":15,"thinking_tokens":5,"cache_read_tokens":400}}}"#,
        "\n",
    );
    let out = parse_agy_output(interrupted);
    assert_eq!(out.conversation_id.as_deref(), Some("conv-cut"));
    assert_eq!(out.text, "step1\nstep2");
    assert_eq!(
        out.usage,
        Some(TokenUsage {
            input_tokens: 700,
            output_tokens: 40,
            thinking_tokens: 15,
            cache_read_tokens: 400,
            total_tokens: 740,
        })
    );

    // 2. Single-object `--output-format json`.
    let single_json = r#"{"conversation_id":"conv-json","status":"SUCCESS","response":"hello\nworld","duration_seconds":1.0,"num_turns":1,"usage":{"input_tokens":300,"output_tokens":12,"thinking_tokens":4,"cache_read_tokens":50,"total_tokens":312}}"#;
    let mut single_lines = Vec::new();
    let single_out = AgyStreamParser::new().finish(single_json, |l| single_lines.push(l.to_string()));
    assert_eq!(single_lines, vec!["hello", "world"]);
    assert_eq!(single_out.text, "hello\nworld");
    assert_eq!(single_out.usage.unwrap().total_tokens, 312);

    // 3. Plain text containing an unrelated JSON object line is NOT misclassified.
    let plain = "Checking output:\n{\"unrelated\": 42}\nDone.\n";
    let mut plain_lines = Vec::new();
    let plain_out = AgyStreamParser::new().finish(plain, |l| plain_lines.push(l.to_string()));
    assert_eq!(plain_lines, vec!["Checking output:", "{\"unrelated\": 42}", "Done."]);
    assert_eq!(plain_out.text, plain);
    assert_eq!(plain_out.usage, None);
}

#[test]
fn agent_and_review_loops_log_per_invocation_token_usage_from_stream_json() {
    let tmp = TempDir::new("agent-review-tokens");
    let (ctx, _home) = make_ctx(tmp.path());
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    // 1. Agent loop logs per-iteration token usage and accumulates total_usage.
    let opts = AgentOptions {
        command: "agy".to_string(),
        model: None,
        name: "agent".to_string(),
        comms_socket_dir: None,
        teammates: Vec::new(),
        git_coord: None,
        prompt: "add tests".to_string(),
        max_iterations: 3,
        overrides: InvocationOverrides::default(),
    };
    let mut log_buf = Vec::new();
    let mut iter_count = 0usize;
    let agent_res = run_agent_loop_with_log(
        &cfg,
        &opts,
        &ctx,
        &EmptyWorktreeInspector,
        &mut log_buf,
        |inv, on_line| {
            iter_count += 1;
            assert!(inv.args.windows(2).any(|w| w == ["--output-format", "stream-json"]));
            let (body, usage) = if iter_count == 1 {
                (
                    "Step 1 progress...\n<ai_agent_status>\n<done>false</done>\n<summary>Drafted tests</summary>\n<next_steps>Run cargo test</next_steps>\n</ai_agent_status>\n",
                    TokenUsage {
                        input_tokens: 1000,
                        output_tokens: 100,
                        thinking_tokens: 40,
                        cache_read_tokens: 200,
                        total_tokens: 1100,
                    },
                )
            } else {
                (
                    "Tests pass!\n<ai_agent_status>\n<done>true</done>\n<summary>Verified tests</summary>\n<commit_message>test: add coverage</commit_message>\n</ai_agent_status>\n",
                    TokenUsage {
                        input_tokens: 600,
                        output_tokens: 50,
                        thinking_tokens: 10,
                        cache_read_tokens: 800,
                        total_tokens: 650,
                    },
                )
            };
            let stream = make_stream_json(&format!("conv-{iter_count}"), body, usage);
            for line in stream.lines() {
                on_line(line);
            }
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: stream,
            })
        },
    )
    .unwrap();

    assert_eq!(agent_res.iterations_run, 2);
    assert_eq!(
        agent_res.token_usage,
        TokenUsage {
            input_tokens: 1600,
            output_tokens: 150,
            thinking_tokens: 50,
            cache_read_tokens: 1000,
            total_tokens: 1750,
        }
    );
    assert_eq!(agent_res.history[0].usage.unwrap().total_tokens, 1100);
    assert_eq!(agent_res.history[1].usage.unwrap().total_tokens, 650);
    let agent_log = String::from_utf8(log_buf).unwrap();
    assert!(agent_log.contains("[ai agent]   [iter 1] Step 1 progress..."));
    assert!(!agent_log.contains("<ai_agent_status>"));
    assert!(agent_log.contains(
        "[ai agent]   tokens: total=1100 (input=1000, output=100, thinking=40, cache_read=200)"
    ));
    assert!(agent_log.contains(
        "[ai agent]   tokens: total=650 (input=600, output=50, thinking=10, cache_read=800)"
    ));

    // 2. Review loop logs per-iteration tokens and includes Tokens line in formatted report.
    let review_opts = ReviewOptions {
        command: "agy".to_string(),
        model: None,
        name: "reviewer".to_string(),
        comms_socket_dir: tmp.path().join("sock"),
        focus: None,
        base_ref: None,
        max_iterations: 2,
        overrides: InvocationOverrides::default(),
    };
    let rev_inspector = StaticReviewInspector(ReviewGitContext {
        is_git_repo: true,
        scope: ReviewScope::WorkingTree,
        ..ReviewGitContext::default()
    });
    let mut rev_log = Vec::new();
    let rev_res = run_review_loop_with_log(
        &cfg,
        &review_opts,
        &ctx,
        &rev_inspector,
        &mut rev_log,
        |_inv, on_line| {
            let body = "Checking diff...\n<ai_review_status>\n<done>true</done>\n<verdict>approve</verdict>\n<summary>Looks good</summary>\n<findings>No issues found.</findings>\n</ai_review_status>\n";
            let stream = make_stream_json(
                "conv-rev-1",
                body,
                TokenUsage {
                    input_tokens: 2000,
                    output_tokens: 80,
                    thinking_tokens: 25,
                    cache_read_tokens: 500,
                    total_tokens: 2080,
                },
            );
            for line in stream.lines() {
                on_line(line);
            }
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: stream,
            })
        },
    )
    .unwrap();
    assert!(rev_res.usage_reported);
    assert_eq!(rev_res.token_usage.total_tokens, 2080);
    let rev_log_str = String::from_utf8(rev_log).unwrap();
    assert!(rev_log_str.contains(
        "[ai review]   tokens: total=2080 (input=2000, output=80, thinking=25, cache_read=500)"
    ));
    let report = format_review_report(&rev_res);
    assert!(report.contains("Tokens: total=2080 (input=2000, output=80, thinking=25, cache_read=500)"));
}

#[test]
fn token_usage_tracker_aggregates_by_agent_and_total_and_writes_json() {
    let tmp = TempDir::new("tracker-json");
    let tracker = TokenUsageTracker::new();
    tracker.record(
        "coordinator",
        "coordinator",
        "agy",
        1,
        InvocationOutcomeStatus::Success,
        1.2345,
        Some("c-1".to_string()),
        Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            thinking_tokens: 5,
            cache_read_tokens: 10,
            total_tokens: 120,
        }),
    );
    tracker.record(
        "coder-1",
        "coder",
        "agy",
        1,
        InvocationOutcomeStatus::Success,
        2.5,
        Some("w-1".to_string()),
        Some(TokenUsage {
            input_tokens: 500,
            output_tokens: 100,
            thinking_tokens: 30,
            cache_read_tokens: 200,
            total_tokens: 600,
        }),
    );
    tracker.record(
        "coder-1",
        "coder",
        "agy",
        2,
        InvocationOutcomeStatus::Success,
        1.5,
        Some("w-2".to_string()),
        Some(TokenUsage {
            input_tokens: 300,
            output_tokens: 40,
            thinking_tokens: 10,
            cache_read_tokens: 400,
            total_tokens: 340,
        }),
    );

    let report = tracker.build_report();
    assert_eq!(report.invocations.len(), 3);
    assert_eq!(report.invocations[0].sequence, 1);
    assert_eq!(report.invocations[0].duration_seconds, 1.235);
    assert_eq!(report.by_agent["coder-1"].invocations, 2);
    assert_eq!(report.by_agent["coder-1"].usage.total_tokens, 940);
    assert_eq!(report.total.invocations, 3);
    assert_eq!(
        report.total.usage,
        TokenUsage {
            input_tokens: 900,
            output_tokens: 160,
            thinking_tokens: 45,
            cache_read_tokens: 610,
            total_tokens: 1060,
        }
    );

    let out_path = tmp.path().join("nested/report.json");
    report.write_to_file(&out_path).unwrap();
    let raw = fs::read_to_string(&out_path).unwrap();
    let parsed: SwarmTokenReport = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed, report);
}

#[test]
fn cli_swarm_e2e_outputs_json_token_report_including_coordinator_workers_and_merge_agent() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("cli-swarm-token-report");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("server.js");
    let coord_turn = tmp.path().join("coord-turn");
    let token_report_file = tmp.path().join("reports/tokens.json");
    let log_file = tmp.path().join("reports/swarm.log");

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
branch: feature/merged-tokens
prompt: Update shared.txt from two workers
limits:
  max_concurrent_agents: 2
  max_total_agents: 2
coordinator:
  name: lead
  max_iterations: 4
agents:
  - name: coder
    count: 2
    prompt: Edit shared.txt.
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
    exit 0
fi
if [ "$1" = "run" ]; then
    host_comms=""
    host_sock=""
    agent_name=""
    swarm_role=""
    merge_source=""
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
                ISOLATE_SWARM_MERGE_SOURCE=*) merge_source="${{arg#ISOLATE_SWARM_MERGE_SOURCE=}}" ;;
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

    # Verify --output-format stream-json is passed to every agy invocation
    case " $* " in
        *" --output-format stream-json "*) ;;
        *)
            echo "missing --output-format stream-json in args: $*" >&2
            exit 2
            ;;
    esac

    if [ "$swarm_role" = "coordinator" ]; then
        turn=1
        if [ -f {coord_turn} ]; then
            turn=$(( $(cat {coord_turn}) + 1 ))
        fi
        echo "$turn" > {coord_turn}
        if [ "$turn" -eq 1 ]; then
            printf '%s\n' '{{"event":"init","conversation_id":"lead-t1"}}'
            printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"Launching two coders\n","usage":{{"input_tokens":100,"output_tokens":20,"thinking_tokens":5,"cache_read_tokens":0,"total_tokens":120}}}}}}'
            printf '%s\n' '{{"event":"result","result":{{"conversation_id":"lead-t1","status":"SUCCESS","response":"Launching two coders\n<ai_coordinator_status>\n<done>false</done>\n<summary>Started coder-a and coder-b</summary>\n<actions>\n- action: start\n  role: coder\n  name: coder-a\n- action: start\n  role: coder\n  name: coder-b\n</actions>\n<wait>all</wait>\n</ai_coordinator_status>\n","duration_seconds":0.5,"num_turns":1,"usage":{{"input_tokens":100,"output_tokens":20,"thinking_tokens":5,"cache_read_tokens":0,"total_tokens":120}}}}}}'
        else
            printf '%s\n' '{{"event":"init","conversation_id":"lead-t2"}}'
            printf '%s\n' '{{"event":"result","result":{{"conversation_id":"lead-t2","status":"SUCCESS","response":"All workers done\n<ai_coordinator_status>\n<done>true</done>\n<summary>Both coders finished</summary>\n<actions>[]</actions>\n</ai_coordinator_status>\n","duration_seconds":0.4,"num_turns":1,"usage":{{"input_tokens":150,"output_tokens":30,"thinking_tokens":10,"cache_read_tokens":50,"total_tokens":180}}}}}}'
        fi
        exit 0
    fi

    if [ -n "$merge_source" ]; then
        printf 'merged A and B\n' > "$workdir/shared.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add shared.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit --no-edit >/dev/null
        printf '%s\n' '{{"event":"init","conversation_id":"merge-1"}}'
        printf '%s\n' '{{"event":"result","result":{{"conversation_id":"merge-1","status":"SUCCESS","response":"Resolved conflict\n<ai_agent_status>\n<done>true</done>\n<summary>Combined changes from coder-a and coder-b</summary>\n<commit_message>merge: combine changes</commit_message>\n</ai_agent_status>\n","duration_seconds":0.7,"num_turns":1,"usage":{{"input_tokens":400,"output_tokens":60,"thinking_tokens":15,"cache_read_tokens":100,"total_tokens":460}}}}}}'
        exit 0
    fi

    if [ "$agent_name" = "coder-a" ]; then
        printf 'change from A\n' > "$workdir/shared.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add shared.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat: change A" >/dev/null
        printf '%s\n' '{{"event":"init","conversation_id":"coder-a-1"}}'
        printf '%s\n' '{{"event":"result","result":{{"conversation_id":"coder-a-1","status":"SUCCESS","response":"Updated shared.txt for A\n<ai_agent_status>\n<done>true</done>\n<summary>Applied change A</summary>\n<commit_message>feat: change A</commit_message>\n</ai_agent_status>\n","duration_seconds":0.6,"num_turns":1,"usage":{{"input_tokens":200,"output_tokens":40,"thinking_tokens":12,"cache_read_tokens":20,"total_tokens":240}}}}}}'
        exit 0
    fi

    if [ "$agent_name" = "coder-b" ]; then
        printf 'change from B\n' > "$workdir/shared.txt"
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" add shared.txt
        GIT_AUTHOR_NAME="$author_name" GIT_AUTHOR_EMAIL="$author_email" \
        GIT_COMMITTER_NAME="$author_name" GIT_COMMITTER_EMAIL="$author_email" \
            git -C "$workdir" -c commit.gpgsign=false commit -m "feat: change B" >/dev/null
        printf '%s\n' '{{"event":"init","conversation_id":"coder-b-1"}}'
        printf '%s\n' '{{"event":"result","result":{{"conversation_id":"coder-b-1","status":"SUCCESS","response":"Updated shared.txt for B\n<ai_agent_status>\n<done>true</done>\n<summary>Applied change B</summary>\n<commit_message>feat: change B</commit_message>\n</ai_agent_status>\n","duration_seconds":0.8,"num_turns":1,"usage":{{"input_tokens":300,"output_tokens":50,"thinking_tokens":18,"cache_read_tokens":30,"total_tokens":350}}}}}}'
        exit 0
    fi
    exit 1
fi
exit 1
"#,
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
            "--log-file",
            log_file.to_str().unwrap(),
            "--token-report",
            token_report_file.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
            "feature/merged-tokens",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");

    // 1. Per-invocation token usage was logged to stderr and log_file.
    let log_text = fs::read_to_string(&log_file).unwrap();
    assert!(log_text.contains("[ai swarm:lead]   tokens: total=120 (input=100, output=20, thinking=5, cache_read=0)"));
    assert!(log_text.contains("[ai swarm:lead]   tokens: total=180 (input=150, output=30, thinking=10, cache_read=50)"));
    assert!(log_text.contains("[ai swarm:coder-a]   tokens: total=240 (input=200, output=40, thinking=12, cache_read=20)"));
    assert!(log_text.contains("[ai swarm:coder-b]   tokens: total=350 (input=300, output=50, thinking=18, cache_read=30)"));
    assert!(log_text.contains("[ai swarm:merge:coder-b]   tokens: total=460 (input=400, output=60, thinking=15, cache_read=100)"));

    // 2. Standalone JSON report file was written and parses cleanly.
    let report_json = fs::read_to_string(&token_report_file).unwrap();
    let report: SwarmTokenReport = serde_json::from_str(&report_json).unwrap();

    // 3. Stdout also contains the exact JSON token usage report section.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (_before, after_header) = stdout
        .split_once("=== Swarm Token Usage Report ===\n")
        .expect("expected Swarm Token Usage Report header on stdout");
    let (stdout_json_block, _) = after_header
        .split_once("\nSaved token usage report to:")
        .expect("expected Saved token usage report line after JSON");
    let stdout_report: SwarmTokenReport = serde_json::from_str(stdout_json_block).unwrap();
    assert_eq!(stdout_report, report);

    // 4. Verify all 5 invocations (2 coordinator turns + 2 workers + 1 merge agent) and grand total.
    assert_eq!(report.invocations.len(), 5);
    assert_eq!(report.total.invocations, 5);
    assert_eq!(
        report.total.usage,
        TokenUsage {
            input_tokens: 1150,
            output_tokens: 200,
            thinking_tokens: 60,
            cache_read_tokens: 200,
            total_tokens: 1350,
        }
    );
    assert_eq!(report.by_agent["lead"].invocations, 2);
    assert_eq!(report.by_agent["lead"].usage.total_tokens, 300);
    assert_eq!(report.by_agent["coder-a"].usage.total_tokens, 240);
    assert_eq!(report.by_agent["coder-b"].usage.total_tokens, 350);
    assert_eq!(report.by_agent["merge:coder-b"].role, "merger");
    assert_eq!(report.by_agent["merge:coder-b"].usage.total_tokens, 460);
}

#[test]
fn cli_swarm_e2e_still_outputs_json_token_report_when_command_terminates_with_error() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("cli-swarm-token-error");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let comm_dir = tmp.path().join("comms");
    let project_file = tmp.path().join("swarm.yaml");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("server.js");
    let token_report_file = tmp.path().join("err-tokens.json");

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
prompt: Fail after one turn
coordinator:
  name: lead
  max_iterations: 1
agents:
  - name: coder
    count: 1
    prompt: Work.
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
    exit 0
fi
if [ "$1" = "run" ]; then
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
    case " $* " in
        *" /usr/local/sbin/isolate-comms-server "*)
            exec node {server_js} --socket "$host_sock/comms.sock" --log-dir "$host_comms"
            ;;
    esac
    printf '%s\n' '{{"event":"init","conversation_id":"lead-err"}}'
    printf '%s\n' '{{"event":"result","result":{{"conversation_id":"lead-err","status":"SUCCESS","response":"<ai_coordinator_status><done>false</done><summary>Still not done</summary><actions>[]</actions></ai_coordinator_status>\n","usage":{{"input_tokens":500,"output_tokens":50,"thinking_tokens":10,"cache_read_tokens":0,"total_tokens":550}}}}}}'
    exit 0
fi
exit 1
"#,
        server_js = server_js.display(),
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
            "--token-report",
            token_report_file.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
            "feature/token-error",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected swarm to fail after max_iterations=1");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("=== Swarm Token Usage Report ==="));
    let report: SwarmTokenReport =
        serde_json::from_str(&fs::read_to_string(&token_report_file).unwrap()).unwrap();
    assert_eq!(report.total.invocations, 1);
    assert_eq!(report.total.usage.total_tokens, 550);
    assert_eq!(report.invocations[0].agent, "lead");
    assert_eq!(report.invocations[0].status, InvocationOutcomeStatus::Success);
}
