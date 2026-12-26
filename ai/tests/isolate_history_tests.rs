use ai::isolate::config::{Config, ToolName, DEFAULT_CONFIG_YAML};
use ai::isolate::history::{
    build_session_record, extract_user_request_text, fallback_summary, format_utc_timestamp,
    parse_agy_transcript, parse_ask_question_pairs, parse_pi_session, parse_summary_response,
    summarize_session_with_runner, CapturedSession, SessionRecorder, RECORD_CONTAINER_DIR,
};
use ai::isolate::image::{ISOLATE_NET_INIT_LABEL, ISOLATE_PI_LABEL};
use ai::isolate::runner::{HostContext, InvocationOverrides, RunOutput};
use ai::project::{
    append_isolate_session_to_project_file, append_isolate_session_yaml, find_project_file_in_dir,
    load_project, render_default_project_yaml, InteractionKind, IsolateSessionRecord,
    RecordedInteraction, DEFAULT_PROJECT_FILENAME, LEGACY_PROJECT_FILENAME,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "isolate-history-test-{prefix}-{nanos}-{}",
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

fn make_ctx(tmp: &Path) -> (HostContext, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let agy_bin = bin_dir.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho agy\n").unwrap();
    fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
    env_vars.insert("TERM".to_string(), "xterm-256color".to_string());

    let ctx = HostContext {
        uid: 1000,
        gid: 1000,
        home: home.clone(),
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty: true,
        path_env: Some(bin_dir.into_os_string()),
        env_vars,
        host_non_private_ips: Vec::new(),
        kvm_gid: None,
    };
    (ctx, home, agy_bin)
}

#[test]
fn find_project_file_in_dir_prefers_swarm_yaml_and_falls_back_to_project_yaml() {
    let tmp = TempDir::new("detect");
    let dir = tmp.path().join("proj");
    fs::create_dir_all(&dir).unwrap();

    assert_eq!(find_project_file_in_dir(&dir), None);
    assert_eq!(find_project_file_in_dir(&tmp.path().join("missing")), None);

    let project_yaml = dir.join(LEGACY_PROJECT_FILENAME);
    fs::write(&project_yaml, "cwd: .\ncommdir: ./comms\n").unwrap();
    assert_eq!(
        find_project_file_in_dir(&dir),
        Some(project_yaml.clone())
    );

    let swarm_yaml = dir.join(DEFAULT_PROJECT_FILENAME);
    fs::write(&swarm_yaml, "cwd: .\ncommdir: ./comms\n").unwrap();
    assert_eq!(find_project_file_in_dir(&dir), Some(swarm_yaml));
}

#[test]
fn parses_agy_transcript_prompts_and_ask_question_responses_in_both_formats() {
    assert_eq!(
        extract_user_request_text(
            "<USER_REQUEST>\nAdd session recording\nwith tests\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nTime\n</ADDITIONAL_METADATA>"
        ),
        "Add session recording\nwith tests"
    );

    let full_jsonl = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-26T12:00:00Z","content":"<USER_REQUEST>\nImplement feature A\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-26T12:00:05Z","content":"Before implementing, two questions:","tool_calls":[{"name":"read_file","args":{"Path":"/tmp/x"}},{"name":"ask_question","args":{"questions":[{"question":"Which filename?","options":["swarm.yaml","project.yaml"]},{"question":"Use LLM summary?","options":["Yes","No"]}]}}]}"#,
        "\n",
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-26T12:00:06Z","content":"file contents"}"#,
        "\n",
        r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-26T12:01:00Z","content":"Created At: 2026-12-26T12:00:06Z\nCompleted At: 2026-12-26T12:01:00Z\nDuration: 54s\nA1: swarm.yaml\nA2: Yes\nwith fallback"}"#,
        "\n",
        r#"{"step_index":4,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-26T12:05:00Z","content":"<USER_REQUEST>\nAlso update README\n</USER_REQUEST>"}"#,
        "\n",
    );

    let parsed = parse_agy_transcript(full_jsonl, 0);
    assert_eq!(parsed.interactions.len(), 4);
    assert_eq!(parsed.interactions[0].kind, InteractionKind::Prompt);
    assert_eq!(
        parsed.interactions[0].text.as_deref(),
        Some("Implement feature A")
    );
    assert_eq!(
        parsed.interactions[0].timestamp.as_deref(),
        Some("2026-12-26T12:00:00Z")
    );

    assert_eq!(
        parsed.interactions[1].kind,
        InteractionKind::QuestionResponse
    );
    assert_eq!(
        parsed.interactions[1].question.as_deref(),
        Some("Which filename?")
    );
    assert_eq!(
        parsed.interactions[1].response.as_deref(),
        Some("swarm.yaml")
    );

    assert_eq!(
        parsed.interactions[2].kind,
        InteractionKind::QuestionResponse
    );
    assert_eq!(
        parsed.interactions[2].question.as_deref(),
        Some("Use LLM summary?")
    );
    assert_eq!(
        parsed.interactions[2].response.as_deref(),
        Some("Yes\nwith fallback")
    );

    assert_eq!(parsed.interactions[3].kind, InteractionKind::Prompt);
    assert_eq!(
        parsed.interactions[3].text.as_deref(),
        Some("Also update README")
    );

    // Compact transcript.jsonl encodes `questions` as a JSON string.
    let string_questions = serde_json::Value::String(
        r#"[{"question":"Pick a backend","options":["docker","bwrap"]}]"#.to_string(),
    );
    let pairs = parse_ask_question_pairs(
        &string_questions,
        "Created At: 2026-12-26T12:00:00Z\nDuration: 5s\nA1: docker",
    );
    assert_eq!(
        pairs,
        vec![("Pick a backend".to_string(), "docker".to_string())]
    );

    // Resuming skips baseline lines cleanly.
    let resumed = parse_agy_transcript(full_jsonl, 4);
    assert_eq!(resumed.interactions.len(), 1);
    assert_eq!(
        resumed.interactions[0].text.as_deref(),
        Some("Also update README")
    );
}

#[test]
fn parses_pi_session_active_branch_prompts_and_question_tools() {
    let pi_jsonl = concat!(
        r#"{"type":"session","version":3,"id":"sess-42","timestamp":"2026-12-26T12:00:00Z","cwd":"/work"}"#,
        "\n",
        r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-26T12:00:01Z","message":{"role":"user","content":"Initial prompt","timestamp":1000}}"#,
        "\n",
        r#"{"type":"message","id":"m2_abandoned","parentId":"m1","timestamp":"2026-12-26T12:00:02Z","message":{"role":"user","content":"Abandoned branch prompt","timestamp":2000}}"#,
        "\n",
        r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-26T12:00:03Z","message":{"role":"assistant","content":[{"type":"text","text":"Checking preferences"},{"type":"toolCall","id":"tc1","name":"ask_question","arguments":{"question":"Target branch?"}}],"timestamp":3000}}"#,
        "\n",
        r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-26T12:00:04Z","message":{"role":"toolResult","toolCallId":"tc1","toolName":"ask_question","content":[{"type":"text","text":"main"}],"isError":false,"timestamp":4000}}"#,
        "\n",
        r#"{"type":"message","id":"m4","parentId":"m3","timestamp":"2026-12-26T12:00:05Z","message":{"role":"user","content":[{"type":"text","text":"Follow-up block prompt"}],"timestamp":5000}}"#,
        "\n",
    );

    let parsed = parse_pi_session(pi_jsonl, 0);
    assert_eq!(parsed.conversation_id.as_deref(), Some("sess-42"));
    assert_eq!(parsed.interactions.len(), 3);
    assert_eq!(parsed.interactions[0].kind, InteractionKind::Prompt);
    assert_eq!(
        parsed.interactions[0].text.as_deref(),
        Some("Initial prompt")
    );
    assert_eq!(
        parsed.interactions[1].kind,
        InteractionKind::QuestionResponse
    );
    assert_eq!(
        parsed.interactions[1].question.as_deref(),
        Some("Target branch?")
    );
    assert_eq!(parsed.interactions[1].response.as_deref(), Some("main"));
    assert_eq!(parsed.interactions[2].kind, InteractionKind::Prompt);
    assert_eq!(
        parsed.interactions[2].text.as_deref(),
        Some("Follow-up block prompt")
    );
    assert!(!parsed.transcript_context.contains("Abandoned branch prompt"));

    // Skipping the first 5 lines (header + m1 + m2_abandoned + m2 + m3) keeps only m4.
    let resumed = parse_pi_session(pi_jsonl, 5);
    assert_eq!(resumed.interactions.len(), 1);
    assert_eq!(
        resumed.interactions[0].text.as_deref(),
        Some("Follow-up block prompt")
    );
}

#[test]
fn appends_sessions_to_project_yaml_preserving_comments_and_round_tripping() {
    let tmp = TempDir::new("yaml-append");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let base_yaml = render_default_project_yaml(
        "demo",
        ".",
        "./comms",
        Some("main"),
        "Build demo app",
    );

    let rec1 = IsolateSessionRecord {
        timestamp: "2026-12-26T12:10:00Z".to_string(),
        command: "agy".to_string(),
        args: vec!["--model".to_string(), "pro".to_string()],
        conversation_id: Some("conv-1".to_string()),
        summary: "Added isolate session recording.\n- Detects swarm.yaml or project.yaml\n- Appends replayable history".to_string(),
        interactions: vec![
            RecordedInteraction {
                kind: InteractionKind::Prompt,
                timestamp: Some("2026-12-26T12:00:00Z".to_string()),
                text: Some("Record prompts: include \"quotes\" & #hashes\nand multiline lines".to_string()),
                question: None,
                response: None,
            },
            RecordedInteraction {
                kind: InteractionKind::QuestionResponse,
                timestamp: Some("2026-12-26T12:01:00Z".to_string()),
                text: None,
                question: Some("Which file?".to_string()),
                response: Some("  leading-space answer".to_string()),
            },
        ],
    };

    let rec2 = IsolateSessionRecord {
        timestamp: "2026-12-26T12:20:00Z".to_string(),
        command: "pi".to_string(),
        args: Vec::new(),
        conversation_id: None,
        summary: "Refined test coverage for replay.".to_string(),
        interactions: vec![RecordedInteraction {
            kind: InteractionKind::Prompt,
            timestamp: None,
            text: Some("Add edge-case tests".to_string()),
            question: None,
            response: None,
        }],
    };

    let project_path = tmp.path().join("swarm.yaml");
    fs::write(&project_path, &base_yaml).unwrap();

    append_isolate_session_to_project_file(&project_path, &rec1).unwrap();
    append_isolate_session_to_project_file(&project_path, &rec2).unwrap();

    let final_raw = fs::read_to_string(&project_path).unwrap();
    // Comments from the original template are preserved.
    assert!(final_raw.contains("# AI project configuration"));
    assert!(final_raw.contains("# Optional MCP servers forwarded to all agents"));

    let loaded = load_project(&project_path, &home).unwrap();
    assert_eq!(loaded.name, "demo");
    assert_eq!(loaded.sessions, vec![rec1.clone(), rec2.clone()]);

    // Also handles `sessions: []` followed by another top-level key.
    let with_empty = "name: demo\ncwd: .\ncommdir: ./comms\nsessions: []\nbranch: main\n";
    let after_empty = append_isolate_session_yaml(with_empty, &rec1).unwrap();
    let after_second = append_isolate_session_yaml(&after_empty, &rec2).unwrap();
    let parsed_val: serde_yaml::Value = serde_yaml::from_str(&after_second).unwrap();
    assert_eq!(parsed_val["branch"].as_str(), Some("main"));
    let parsed_sessions: Vec<IsolateSessionRecord> =
        serde_yaml::from_value(parsed_val["sessions"].clone()).unwrap();
    assert_eq!(parsed_sessions, vec![rec1, rec2]);
}

#[test]
fn summarizes_session_via_isolated_agent_and_falls_back_on_error() {
    let tmp = TempDir::new("summarize");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path());
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    let captured = CapturedSession {
        conversation_id: Some("c-1".to_string()),
        interactions: vec![
            RecordedInteraction {
                kind: InteractionKind::Prompt,
                timestamp: None,
                text: Some("Create a new subcommand".to_string()),
                question: None,
                response: None,
            },
            RecordedInteraction {
                kind: InteractionKind::QuestionResponse,
                timestamp: None,
                text: None,
                question: Some("Which output format?".to_string()),
                response: Some("YAML".to_string()),
            },
        ],
        transcript_context: "User prompt:\nCreate a new subcommand\n\nAgent question: Which output format?\nUser response: YAML".to_string(),
    };

    // 1. Successful `agy` summarisation via read-only non-TTY invocation without capture mount.
    let mut saw_readonly = false;
    let mut saw_no_tty = false;
    let mut saw_no_record_mount = false;
    let (summary, used_fallback, warning) = summarize_session_with_runner(
        &cfg,
        "agy",
        &[],
        &InvocationOverrides::default(),
        &ctx,
        &captured,
        |inv| {
            saw_readonly = inv
                .args
                .windows(2)
                .any(|w| w[0] == "-v" && w[1].ends_with(":ro") && w[1].contains(&ctx.cwd.display().to_string()));
            saw_no_tty = !inv.args.contains(&"-t".to_string());
            saw_no_record_mount = !inv.args.iter().any(|a| a.contains(RECORD_CONTAINER_DIR));
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: r#"{"event":"result","result":{"response":"<ai_session_summary>\nUser requested a new subcommand with YAML output.\n</ai_session_summary>"}}"#
                    .to_string(),
            })
        },
    );
    assert!(saw_readonly);
    assert!(saw_no_tty);
    assert!(saw_no_record_mount);
    assert!(!used_fallback);
    assert!(warning.is_none());
    assert_eq!(summary, "User requested a new subcommand with YAML output.");

    // 2. Successful `pi` summarisation passes `--no-session` and `--no-tools`.
    let mut saw_pi_flags = false;
    let (pi_summary, pi_fb, _) = summarize_session_with_runner(
        &cfg,
        "pi",
        &[],
        &InvocationOverrides::default(),
        &ctx,
        &captured,
        |inv| {
            saw_pi_flags = inv.args.contains(&"--no-session".to_string())
                && inv.args.contains(&"--no-tools".to_string());
            Ok(RunOutput {
                exit_code: Some(0),
                success: true,
                stdout: r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"<ai_session_summary>\nPi summary text.\n</ai_session_summary>"}]}}"#.to_string(),
            })
        },
    );
    assert!(saw_pi_flags);
    assert!(!pi_fb);
    assert_eq!(pi_summary, "Pi summary text.");

    // 3. Failure falls back cleanly to deterministic summary.
    let (fb_summary, used_fb, warn) = summarize_session_with_runner(
        &cfg,
        "agy",
        &[],
        &InvocationOverrides::default(),
        &ctx,
        &captured,
        |_inv| {
            Ok(RunOutput {
                exit_code: Some(1),
                success: false,
                stdout: String::new(),
            })
        },
    );
    assert!(used_fb);
    assert!(warn.is_some());
    assert_eq!(fb_summary, fallback_summary(&captured));
    assert!(fb_summary.contains("Create a new subcommand"));
    assert!(fb_summary.contains("Which output format?"));
    assert!(fb_summary.contains("YAML"));

    // Verify timestamp formatting and tag fallback parsing.
    assert_eq!(
        format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(0)),
        "1970-01-01T00:00:00Z"
    );
    assert_eq!(
        parse_summary_response("Plain response without tags"),
        Some("Plain response without tags".to_string())
    );
    let rec = build_session_record(
        "agy",
        &[],
        captured,
        summary,
        "2026-12-26T12:00:00Z".to_string(),
    );
    assert_eq!(rec.conversation_id.as_deref(), Some("c-1"));
}

#[test]
fn session_recorder_wires_mounts_and_collects_agy_and_pi_transcripts() {
    let tmp = TempDir::new("recorder");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path());

    // Agy recorder
    let agy_rec = SessionRecorder::new(ToolName::Agy, &[], &ctx).unwrap();
    let mut agy_ov = InvocationOverrides::default();
    agy_rec.apply_to_overrides(&mut agy_ov);
    assert!(agy_ov
        .extra_mounts
        .iter()
        .any(|m| m.target == Path::new(RECORD_CONTAINER_DIR) && !m.readonly));
    assert!(agy_ov
        .session_record_script
        .as_deref()
        .is_some_and(|s| s.contains("ln -s") && s.contains("agy-brain")));

    let agy_logs = agy_rec
        .host_dir()
        .join("agy-brain/conv-abc/.system_generated/logs");
    fs::create_dir_all(&agy_logs).unwrap();
    fs::write(
        agy_logs.join("transcript_full.jsonl"),
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-26T12:00:00Z","content":"<USER_REQUEST>\nHello agy\n</USER_REQUEST>"}"#,
    )
    .unwrap();
    let collected = agy_rec.collect().unwrap().expect("captured agy session");
    assert_eq!(collected.conversation_id.as_deref(), Some("conv-abc"));
    assert_eq!(collected.interactions.len(), 1);
    assert_eq!(collected.interactions[0].text.as_deref(), Some("Hello agy"));

    // Pi recorder
    let pi_rec = SessionRecorder::new(ToolName::Pi, &[], &ctx).unwrap();
    let mut pi_ov = InvocationOverrides::default();
    pi_rec.apply_to_overrides(&mut pi_ov);
    assert_eq!(
        pi_ov.extra_env.get("PI_CODING_AGENT_SESSION_DIR").map(String::as_str),
        Some("/run/isolate-record/pi-sessions")
    );
    let pi_dir = pi_rec.host_dir().join("pi-sessions/--work--");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::write(
        pi_dir.join("2026-12-26_sess1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"pi-1","timestamp":"2026-12-26T12:00:00Z","cwd":"/work"}"#,
            "\n",
            r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-12-26T12:00:01Z","message":{"role":"user","content":"Hello pi","timestamp":1000}}"#,
            "\n",
        ),
    )
    .unwrap();
    let pi_collected = pi_rec.collect().unwrap().expect("captured pi session");
    assert_eq!(pi_collected.conversation_id.as_deref(), Some("pi-1"));
    assert_eq!(pi_collected.interactions.len(), 1);
    assert_eq!(pi_collected.interactions[0].text.as_deref(), Some("Hello pi"));
}

fn write_fake_docker_for_isolate_history(bin_dir: &Path, script_body: &str) {
    let docker_path = bin_dir.join("docker");
    let full = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"image\" ] && [ \"$2\" = \"inspect\" ]; then\n\
           echo '[{{\"Config\":{{\"Labels\":{{\"{ISOLATE_NET_INIT_LABEL}\":\"1\",\"{ISOLATE_PI_LABEL}\":\"1\"}}}}}}]'\n\
           exit 0\n\
         fi\n\
         {script_body}\n"
    );
    fs::write(&docker_path, full).unwrap();
    fs::set_permissions(&docker_path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn cli_isolate_records_agy_session_into_project_yaml_with_agent_summary() {
    let tmp = TempDir::new("e2e-agy");
    let home = tmp.path().join("home");
    let proj_dir = tmp.path().join("my-proj");
    let bin_dir = tmp.path().join("bin");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&proj_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();

    let agy_bin = local_bin.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho agy\n").unwrap();
    fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let project_yaml = proj_dir.join("project.yaml");
    let initial_yaml = "# Custom user header comment\nname: my-proj\ncwd: .\ncommdir: ./comms\nprompt: initial goal\n";
    fs::write(&project_yaml, initial_yaml).unwrap();

    let call_log = tmp.path().join("docker_calls.log");
    let fake_docker_body = format!(
        r#"
CALL_LOG='{call_log}'
echo "CALL: $*" >> "$CALL_LOG"
RECORD_HOST=""
PREV=""
IS_SUMMARY=0
for arg in "$@"; do
  if [ "$PREV" = "-v" ]; then
    case "$arg" in
      *:/run/isolate-record)
        RECORD_HOST="${{arg%:/run/isolate-record}}"
        ;;
    esac
  fi
  if [ "$arg" = "--print" ]; then
    IS_SUMMARY=1
  fi
  PREV="$arg"
done

if [ "$IS_SUMMARY" = "1" ]; then
  printf '%s\n' '{{"event":"result","result":{{"response":"<ai_session_summary>\nBuilt the widget parser and confirmed YAML output format.\n</ai_session_summary>"}}}}'
  exit 0
fi

if [ -n "$RECORD_HOST" ]; then
  LOG_DIR="$RECORD_HOST/agy-brain/conv-e2e-1/.system_generated/logs"
  mkdir -p "$LOG_DIR"
  cat > "$LOG_DIR/transcript_full.jsonl" <<'EOF'
{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-26T12:10:00Z","content":"<USER_REQUEST>\nBuild a widget parser\n</USER_REQUEST>"}}
{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-26T12:10:05Z","tool_calls":[{{"name":"ask_question","args":{{"questions":[{{"question":"Output format?"}}]}}}}]}}
{{"step_index":2,"source":"MODEL","type":"GENERIC","created_at":"2026-12-26T12:10:20Z","content":"Created At: 2026-12-26T12:10:05Z\nDuration: 15s\nA1: YAML"}}
{{"step_index":3,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-26T12:11:00Z","content":"<USER_REQUEST>\nAdd unit tests too\n</USER_REQUEST>"}}
EOF
fi
exit 0
"#,
        call_log = call_log.display()
    );
    write_fake_docker_for_isolate_history(&bin_dir, &fake_docker_body);

    let bin = env!("CARGO_BIN_EXE_ai");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", proj_dir.to_str().unwrap(), "agy"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let updated_raw = fs::read_to_string(&project_yaml).unwrap();
    assert!(updated_raw.contains("# Custom user header comment"));
    let loaded = load_project(&project_yaml, &home).unwrap();
    assert_eq!(loaded.sessions.len(), 1);
    let s = &loaded.sessions[0];
    assert_eq!(s.command, "agy");
    assert_eq!(s.conversation_id.as_deref(), Some("conv-e2e-1"));
    assert_eq!(
        s.summary,
        "Built the widget parser and confirmed YAML output format."
    );
    assert_eq!(s.interactions.len(), 3);
    assert_eq!(
        s.interactions[0].text.as_deref(),
        Some("Build a widget parser")
    );
    assert_eq!(s.interactions[1].question.as_deref(), Some("Output format?"));
    assert_eq!(s.interactions[1].response.as_deref(), Some("YAML"));
    assert_eq!(
        s.interactions[2].text.as_deref(),
        Some("Add unit tests too")
    );
}

#[test]
fn cli_isolate_records_pi_session_into_swarm_yaml_with_fallback_and_skips_empty_runs() {
    let tmp = TempDir::new("e2e-pi");
    let home = tmp.path().join("home");
    let proj_dir = tmp.path().join("my-proj");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&proj_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let swarm_yaml = proj_dir.join("swarm.yaml");
    let project_yaml = proj_dir.join("project.yaml");
    let initial_swarm = "name: my-proj\ncwd: .\ncommdir: ./comms\nprompt: base\n";
    let initial_legacy = "name: legacy\ncwd: .\ncommdir: ./comms\nprompt: legacy\n";
    fs::write(&swarm_yaml, initial_swarm).unwrap();
    fs::write(&project_yaml, initial_legacy).unwrap();

    // Fake docker: records a pi session when PI_CODING_AGENT_SESSION_DIR is set (unless `--help`
    // is passed), and fails on the `--print` summarisation call to exercise deterministic fallback.
    let fake_docker_body = r#"
RECORD_HOST=""
PREV=""
IS_SUMMARY=0
IS_HELP=0
SAW_PI_SESSION_ENV=0
for arg in "$@"; do
  if [ "$PREV" = "-v" ]; then
    case "$arg" in
      *:/run/isolate-record)
        RECORD_HOST="${arg%:/run/isolate-record}"
        ;;
    esac
  fi
  if [ "$PREV" = "-e" ] && [ "$arg" = "PI_CODING_AGENT_SESSION_DIR=/run/isolate-record/pi-sessions" ]; then
    SAW_PI_SESSION_ENV=1
  fi
  if [ "$arg" = "--print" ]; then
    IS_SUMMARY=1
  fi
  if [ "$arg" = "--help" ]; then
    IS_HELP=1
  fi
  PREV="$arg"
done

if [ "$IS_SUMMARY" = "1" ]; then
  exit 1
fi

if [ "$IS_HELP" = "1" ]; then
  exit 0
fi

if [ -n "$RECORD_HOST" ] && [ "$SAW_PI_SESSION_ENV" = "1" ]; then
  SESS_DIR="$RECORD_HOST/pi-sessions/--proj--"
  mkdir -p "$SESS_DIR"
  cat > "$SESS_DIR/2026-12-26_p1.jsonl" <<'EOF'
{"type":"session","version":3,"id":"pi-sess-99","timestamp":"2026-12-26T12:30:00Z","cwd":"/proj"}
{"type":"message","id":"u1","parentId":null,"timestamp":"2026-12-26T12:30:01Z","message":{"role":"user","content":"Fix the auth middleware","timestamp":1000}}
EOF
fi
exit 0
"#;
    write_fake_docker_for_isolate_history(&bin_dir, fake_docker_body);

    let bin = env!("CARGO_BIN_EXE_ai");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. `--help` produces no transcript, so neither YAML file changes.
    let help_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", proj_dir.to_str().unwrap(), "pi", "--help"])
        .output()
        .unwrap();
    assert!(help_out.status.success());
    assert_eq!(fs::read_to_string(&swarm_yaml).unwrap(), initial_swarm);
    assert_eq!(fs::read_to_string(&project_yaml).unwrap(), initial_legacy);

    // 2. Interactive `pi` session updates `swarm.yaml` (preferred over `project.yaml`) and falls
    //    back cleanly when summarisation fails.
    let run_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", proj_dir.to_str().unwrap(), "pi"])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(String::from_utf8_lossy(&run_out.stderr).contains("deterministic summary fallback"));

    // Legacy `project.yaml` was not touched because `swarm.yaml` took precedence.
    assert_eq!(fs::read_to_string(&project_yaml).unwrap(), initial_legacy);

    let loaded = load_project(&swarm_yaml, &home).unwrap();
    assert_eq!(loaded.sessions.len(), 1);
    assert_eq!(loaded.sessions[0].command, "pi");
    assert_eq!(
        loaded.sessions[0].conversation_id.as_deref(),
        Some("pi-sess-99")
    );
    assert!(loaded.sessions[0].summary.contains("Fix the auth middleware"));
    assert_eq!(loaded.sessions[0].interactions.len(), 1);
    assert_eq!(
        loaded.sessions[0].interactions[0].text.as_deref(),
        Some("Fix the auth middleware")
    );
}
