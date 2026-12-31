use ai::console::{
    classify_log_line, should_use_color_with_env, ConsoleColorRegistry, ConsoleLogger, LogSource,
    AGENT_ANSI_COLORS, ANSI_RESET, COMMS_ANSI_COLOR,
};
use ai::isolate::image::ISOLATE_COMMS_SERVER_SCRIPT;
use ai::usage::{AgentStreamLine, AgentStreamParser};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "console-test-{prefix}-{nanos}-{}",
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

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn to_string_lossy(&self) -> String {
        let guard = self.0.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
    fs::write(dir.join("README.md"), "# console color test\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);
}

#[test]
fn comms_color_is_strictly_reserved_and_never_assigned_to_any_agent() {
    assert!(!AGENT_ANSI_COLORS.contains(&COMMS_ANSI_COLOR));
    for &c in AGENT_ANSI_COLORS {
        assert_ne!(c, "\x1b[36m", "agent palette must not use cyan");
        assert_ne!(c, "\x1b[96m", "agent palette must not use bright cyan");
    }

    let mut reg = ConsoleColorRegistry::new();
    let comms = reg.comms_color();
    assert_eq!(comms, COMMS_ANSI_COLOR);

    // First `AGENT_ANSI_COLORS.len()` distinct agents must all get pairwise distinct colours.
    let mut first_round = BTreeSet::new();
    for i in 0..AGENT_ANSI_COLORS.len() {
        let name = format!("agent-{i}");
        let color = reg.color_for_agent(&name);
        assert_ne!(color, comms, "agent '{name}' must never receive comms colour");
        assert!(
            first_round.insert(color),
            "expected distinct colour for agent '{name}'"
        );
    }

    // Even after wrapping past palette size, comms colour is STILL never reused for any agent.
    for i in AGENT_ANSI_COLORS.len()..25 {
        let name = format!("agent-{i}");
        let color = reg.color_for_agent(&name);
        assert_ne!(color, comms, "agent '{name}' must never receive comms colour");
    }

    // Repeated lookups for the same agent return the exact same colour.
    assert_eq!(reg.color_for_agent("agent-0"), AGENT_ANSI_COLORS[0]);
    assert_eq!(reg.color_for_agent("agent-1"), AGENT_ANSI_COLORS[1]);
}

#[test]
fn should_use_color_respects_no_color_force_and_tty() {
    let env_map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    };

    let empty = env_map(&[]);
    assert!(should_use_color_with_env(true, |k| empty.get(k).cloned()));
    assert!(!should_use_color_with_env(false, |k| empty.get(k).cloned()));

    let forced = env_map(&[("CLICOLOR_FORCE", "1")]);
    assert!(should_use_color_with_env(false, |k| forced.get(k).cloned()));

    let no_color = env_map(&[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")]);
    assert!(!should_use_color_with_env(true, |k| no_color.get(k).cloned()));

    let clicolor_zero = env_map(&[("CLICOLOR", "0")]);
    assert!(!should_use_color_with_env(true, |k| {
        clicolor_zero.get(k).cloned()
    }));
}

#[test]
fn console_logger_colors_comms_and_agents_distinctly_while_keeping_log_file_plain() {
    assert_eq!(
        classify_log_line("[comms #1 2026-12-23T00:00:00Z] a -> all (announce): hi"),
        LogSource::Comms
    );
    assert_eq!(
        classify_log_line("[ai swarm:coder-1]   [iter 1] hello"),
        LogSource::Agent("coder-1".to_string())
    );
    assert_eq!(
        classify_log_line("[ai agent]   [iter 1] hi"),
        LogSource::Agent("agent".to_string())
    );
    assert_eq!(
        classify_log_line("[ai swarm] Starting swarm"),
        LogSource::Orchestrator
    );

    let console_buf = SharedBuffer::default();
    let file_buf = SharedBuffer::default();
    let mut logger = ConsoleLogger::with_sinks(
        Box::new(console_buf.clone()),
        Some(Box::new(file_buf.clone())),
        true,
    );

    let mut comms_sink = logger.writer_for_source(LogSource::Comms);
    writeln!(
        comms_sink,
        "[comms #1 2026-12-23T00:00:00Z] coder-1 -> all (message):\n  multi-line comms body"
    )
    .unwrap();
    writeln!(logger, "[ai swarm] Starting swarm").unwrap();
    writeln!(logger, "[ai swarm:coordinator]   [turn 1] Launching workers").unwrap();
    writeln!(logger, "[ai swarm:coder-1]   [iter 1] Editing src/lib.rs").unwrap();
    writeln!(logger, "[ai swarm:coder-2]   [iter 1] Writing tests").unwrap();
    drop(comms_sink);
    logger.flush().unwrap();

    let console_out = console_buf.to_string_lossy();
    let file_out = file_buf.to_string_lossy();

    // Log file MUST be plain text with zero ANSI escapes.
    assert!(!file_out.contains("\x1b["), "log file leaked ANSI: {file_out:?}");
    assert!(file_out.contains("[comms #1"));
    assert!(file_out.contains("multi-line comms body"));
    assert!(file_out.contains("[ai swarm:coordinator]   [turn 1] Launching workers"));
    assert!(file_out.contains("[ai swarm:coder-1]   [iter 1] Editing src/lib.rs"));
    assert!(file_out.contains("[ai swarm:coder-2]   [iter 1] Writing tests"));

    // Console output colours comms (including indented body line) in COMMS_ANSI_COLOR,
    // each agent in its own distinct colour, and leaves orchestrator header uncoloured.
    let lines: Vec<&str> = console_out.lines().collect();
    let comms_header = lines.iter().find(|l| l.contains("[comms #1")).unwrap();
    let comms_body = lines.iter().find(|l| l.contains("multi-line comms body")).unwrap();
    let orch_line = lines.iter().find(|l| l.contains("[ai swarm] Starting")).unwrap();
    let coord_line = lines.iter().find(|l| l.contains("[ai swarm:coordinator]")).unwrap();
    let coder1_line = lines.iter().find(|l| l.contains("[ai swarm:coder-1]")).unwrap();
    let coder2_line = lines.iter().find(|l| l.contains("[ai swarm:coder-2]")).unwrap();

    assert!(comms_header.starts_with(COMMS_ANSI_COLOR) && comms_header.ends_with(ANSI_RESET));
    assert!(comms_body.starts_with(COMMS_ANSI_COLOR) && comms_body.ends_with(ANSI_RESET));
    assert!(!orch_line.contains("\x1b["));

    assert!(coord_line.starts_with(AGENT_ANSI_COLORS[0]) && coord_line.ends_with(ANSI_RESET));
    assert!(coder1_line.starts_with(AGENT_ANSI_COLORS[1]) && coder1_line.ends_with(ANSI_RESET));
    assert!(coder2_line.starts_with(AGENT_ANSI_COLORS[2]) && coder2_line.ends_with(ANSI_RESET));

    for agent_line in [coord_line, coder1_line, coder2_line] {
        assert!(!agent_line.starts_with(COMMS_ANSI_COLOR));
    }
}

#[test]
fn stream_parser_emits_tool_activity_for_agy_and_pi_without_duplicates() {
    // 1. agy deduplicates tool steps by step_index.
    let agy_lines = [
        r#"{"event":"init","conversation_id":"c-1"}"#,
        r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"read_file"}}"#,
        r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"read_file"}}"#,
        r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#,
        r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"Done\n"}}"#,
    ];
    let mut agy_parser = AgentStreamParser::new();
    let mut agy_text = Vec::new();
    let mut agy_act = Vec::new();
    for l in &agy_lines {
        agy_parser.push_line_events(l, |ev| match ev {
            AgentStreamLine::Text(t) => agy_text.push(t.to_string()),
            AgentStreamLine::Activity(a) => agy_act.push(a.to_string()),
        });
    }
    assert_eq!(agy_text, vec!["Done"]);
    assert_eq!(agy_act, vec!["[tool] read_file", "[tool] run_command"]);

    // 2. pi emits tool_execution_start activity and surfaces tool_execution_end errors.
    let pi_lines = [
        r#"{"type":"session","id":"p-1","version":3}"#,
        r#"{"type":"tool_execution_start","toolName":"bash"}"#,
        r#"{"type":"tool_execution_end","toolName":"bash","isError":false}"#,
        r#"{"type":"tool_execution_start","toolName":"ls"}"#,
        r#"{"type":"tool_execution_end","toolName":"ls","isError":true,"result":{"content":[{"type":"text","text":"ask rule requires UI"}]}}"#,
        r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Checked\n"}}"#,
    ];
    let mut pi_parser = AgentStreamParser::new();
    let mut pi_text = Vec::new();
    let mut pi_act = Vec::new();
    for l in &pi_lines {
        pi_parser.push_line_events(l, |ev| match ev {
            AgentStreamLine::Text(t) => pi_text.push(t.to_string()),
            AgentStreamLine::Activity(a) => pi_act.push(a.to_string()),
        });
    }
    assert_eq!(pi_text, vec!["Checked"]);
    assert_eq!(
        pi_act,
        vec![
            "[tool] bash",
            "[tool] ls",
            "[tool error] ls: ask rule requires UI"
        ]
    );
}

fn extract_leading_ansi(line: &str) -> Option<&str> {
    if !line.starts_with("\x1b[") {
        return None;
    }
    let m_idx = line.find('m')?;
    Some(&line[..=m_idx])
}

#[test]
fn cli_swarm_e2e_logs_comms_and_individual_agent_outputs_in_distinct_colors() {
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let tmp = TempDir::new("swarm-color-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let comm_dir = tmp.path().join("comms");
    let local_bin = home.join(".local/bin");
    let fake_bin = tmp.path().join("fake-bin");
    let server_js = tmp.path().join("server.js");
    let coord_turn = tmp.path().join("coord-turn");
    let log_file = tmp.path().join("swarm.log");
    let project_file = tmp.path().join("swarm.yaml");

    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    init_git_repo(&repo);
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    fs::write(&server_js, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();

    fs::write(
        &project_file,
        format!(
            r#"cwd: {}
commdir: {}
prompt: Colourful swarm test
limits:
  max_concurrent_agents: 2
  max_total_agents: 2
coordinator:
  name: lead
  max_iterations: 4
agents:
  - name: coder
    count: 2
    prompt: Work and log output.
"#,
            repo.display(),
            comm_dir.display()
        ),
    )
    .unwrap();

    let fake_docker = fake_bin.join("docker");
    let docker_script = format!(
        r#"#!/usr/bin/env node
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const serverJs = {server_js:?};
const coordTurnFile = {coord_turn:?};
const args = process.argv.slice(2);

if (args[0] === 'image' && args[1] === 'inspect') {{
  process.stdout.write('[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}}}}]\n');
  process.exit(0);
}}
if (args[0] === 'stop' || args[0] !== 'run') {{
  process.exit(0);
}}

let hostComms = '';
let hostSock = '';
let agentName = '';
let swarmRole = '';
for (let i = 0; i < args.length; i++) {{
  if (args[i] === '-v' && args[i + 1]) {{
    if (args[i + 1].endsWith(':/comms')) hostComms = args[i + 1].slice(0, -':/comms'.length);
    if (args[i + 1].endsWith(':/run/isolate-comms')) hostSock = args[i + 1].slice(0, -':/run/isolate-comms'.length);
  }}
  if (args[i] === '-e' && args[i + 1]) {{
    if (args[i + 1].startsWith('ISOLATE_AGENT_NAME=')) agentName = args[i + 1].slice('ISOLATE_AGENT_NAME='.length);
    if (args[i + 1].startsWith('ISOLATE_SWARM_ROLE=')) swarmRole = args[i + 1].slice('ISOLATE_SWARM_ROLE='.length);
  }}
}}

if (args.includes('/usr/local/sbin/isolate-comms-server')) {{
  process.argv = [process.execPath, serverJs, '--socket', path.join(hostSock, 'comms.sock'), '--log-dir', hostComms];
  require(serverJs);
  return;
}}

function postComms(from, status, cb) {{
  const body = JSON.stringify({{ from, status }});
  const req = http.request({{
    socketPath: path.join(hostSock, 'comms.sock'),
    path: '/announce',
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) }}
  }}, (res) => {{
    res.resume();
    res.on('end', cb);
  }});
  req.on('error', cb);
  req.write(body);
  req.end();
}}

if (swarmRole === 'coordinator') {{
  let turn = 0;
  try {{ turn = parseInt(fs.readFileSync(coordTurnFile, 'utf8'), 10) || 0; }} catch (_) {{}}
  turn += 1;
  fs.writeFileSync(coordTurnFile, String(turn));
  process.stderr.write(`lead stderr turn ${{turn}}\n`);
  postComms('lead', `coordinator turn ${{turn}} online`, () => {{
    const resp = turn === 1
      ? 'Lead starting coder-a and coder-b\n<ai_coordinator_status>\n<done>false</done>\n<summary>Started workers</summary>\n<actions>\n- action: start\n  role: coder\n  name: coder-a\n- action: start\n  role: coder\n  name: coder-b\n</actions>\n<wait>all</wait>\n</ai_coordinator_status>\n'
      : 'Lead finishing swarm\n<ai_coordinator_status>\n<done>true</done>\n<summary>All done</summary>\n<actions>[]</actions>\n<wait>none</wait>\n</ai_coordinator_status>\n';
    process.stdout.write(JSON.stringify({{ event: 'init', conversation_id: `lead-${{turn}}` }}) + '\n');
    process.stdout.write(JSON.stringify({{ event: 'step_update', step_update: {{ step_index: 1, state: 'DONE', step_type: 'tool', tool_name: 'list_dir' }} }}) + '\n');
    process.stdout.write(JSON.stringify({{ event: 'step_update', step_update: {{ step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: resp }} }}) + '\n');
    process.stdout.write(JSON.stringify({{ event: 'result', result: {{ conversation_id: `lead-${{turn}}`, status: 'SUCCESS', response: resp }} }}) + '\n');
    process.exit(0);
  }});
  return;
}}

// Worker agent
process.stderr.write(`${{agentName}} container stderr diagnostic\n`);
postComms(agentName, `${{agentName}} working`, () => {{
  const resp = `${{agentName}} stdout progress line\n<ai_agent_status>\n<done>true</done>\n<summary>${{agentName}} finished</summary>\n<commit_message>feat: ${{agentName}}</commit_message>\n</ai_agent_status>\n`;
  process.stdout.write(JSON.stringify({{ event: 'init', conversation_id: `${{agentName}}-1` }}) + '\n');
  process.stdout.write(JSON.stringify({{ event: 'step_update', step_update: {{ step_index: 1, state: 'DONE', step_type: 'tool', tool_name: 'edit_file' }} }}) + '\n');
  process.stdout.write(JSON.stringify({{ event: 'step_update', step_update: {{ step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: resp }} }}) + '\n');
  process.stdout.write(JSON.stringify({{ event: 'result', result: {{ conversation_id: `${{agentName}}-1`, status: 'SUCCESS', response: resp }} }}) + '\n');
  process.exit(0);
}});
"#,
        server_js = server_js.to_string_lossy(),
        coord_turn = coord_turn.to_string_lossy()
    );
    fs::write(&fake_docker, docker_script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.display());

    // 1. Run with CLICOLOR_FORCE=1 so ANSI colours are emitted on captured stderr.
    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .args([
            "swarm",
            "--no-prompt",
            "--log-file",
            log_file.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
            "feature/console-color",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "swarm failed:\n{stderr}");

    // Extract ANSI colours for comms, lead, coder-a, and coder-b from console stderr.
    let lines: Vec<&str> = stderr.lines().collect();
    let comms_line = lines
        .iter()
        .find(|l| l.contains("[comms #1"))
        .unwrap_or_else(|| panic!("expected comms line on console, got:\n{stderr}"));
    let lead_stdout_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:lead]") && l.contains("Lead starting coder-a"))
        .unwrap_or_else(|| panic!("expected lead stdout line, got:\n{stderr}"));
    let lead_tool_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:lead]") && l.contains("[tool] list_dir"))
        .unwrap_or_else(|| panic!("expected lead tool line, got:\n{stderr}"));
    let lead_stderr_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:lead]") && l.contains("[stderr] lead stderr turn 1"))
        .unwrap_or_else(|| panic!("expected lead stderr line, got:\n{stderr}"));

    let coder_a_stdout_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:coder-a]") && l.contains("coder-a stdout progress line"))
        .unwrap_or_else(|| panic!("expected coder-a stdout line, got:\n{stderr}"));
    let coder_a_tool_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:coder-a]") && l.contains("[tool] edit_file"))
        .unwrap_or_else(|| panic!("expected coder-a tool line, got:\n{stderr}"));
    let coder_a_stderr_line = lines
        .iter()
        .find(|l| {
            l.contains("[ai swarm:coder-a]")
                && l.contains("[stderr] coder-a container stderr diagnostic")
        })
        .unwrap_or_else(|| panic!("expected coder-a stderr line, got:\n{stderr}"));

    let coder_b_stdout_line = lines
        .iter()
        .find(|l| l.contains("[ai swarm:coder-b]") && l.contains("coder-b stdout progress line"))
        .unwrap_or_else(|| panic!("expected coder-b stdout line, got:\n{stderr}"));
    let coder_b_stderr_line = lines
        .iter()
        .find(|l| {
            l.contains("[ai swarm:coder-b]")
                && l.contains("[stderr] coder-b container stderr diagnostic")
        })
        .unwrap_or_else(|| panic!("expected coder-b stderr line, got:\n{stderr}"));

    let comms_color = extract_leading_ansi(comms_line).expect("comms line must be coloured");
    let lead_color = extract_leading_ansi(lead_stdout_line).expect("lead stdout must be coloured");
    let coder_a_color =
        extract_leading_ansi(coder_a_stdout_line).expect("coder-a stdout must be coloured");
    let coder_b_color =
        extract_leading_ansi(coder_b_stdout_line).expect("coder-b stdout must be coloured");

    assert_eq!(comms_color, COMMS_ANSI_COLOR);
    // Consistent colour across stdout, tool activity, and stderr for each agent.
    assert_eq!(extract_leading_ansi(lead_tool_line), Some(lead_color));
    assert_eq!(extract_leading_ansi(lead_stderr_line), Some(lead_color));
    assert_eq!(extract_leading_ansi(coder_a_tool_line), Some(coder_a_color));
    assert_eq!(extract_leading_ansi(coder_a_stderr_line), Some(coder_a_color));
    assert_eq!(extract_leading_ansi(coder_b_stderr_line), Some(coder_b_color));

    // All four colours (comms, lead, coder-a, coder-b) must be pairwise distinct!
    let unique: BTreeSet<&str> = [comms_color, lead_color, coder_a_color, coder_b_color]
        .into_iter()
        .collect();
    assert_eq!(
        unique.len(),
        4,
        "expected 4 distinct colours for comms, lead, coder-a, coder-b; got: {unique:?}"
    );

    // Log file must have all output in plain text (zero ANSI codes).
    let saved_log = fs::read_to_string(&log_file).unwrap();
    assert!(!saved_log.contains("\x1b["), "log file must not contain ANSI escapes");
    assert!(saved_log.contains("[comms #1"));
    assert!(saved_log.contains("[ai swarm:coder-a]   [stderr] coder-a container stderr diagnostic"));
    assert!(saved_log.contains("[ai swarm:coder-b]   [stderr] coder-b container stderr diagnostic"));
    assert!(saved_log.contains("[tool] edit_file"));

    // 2. Re-run with NO_COLOR=1 and confirm zero ANSI escape codes on console stderr.
    let _ = fs::remove_file(&coord_turn);
    let no_color_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("NO_COLOR", "1")
        .env("CLICOLOR_FORCE", "1")
        .args(["swarm", "--no-prompt", tmp.path().to_str().unwrap(), "feature/console-nocolor"])
        .output()
        .unwrap();
    let no_color_stderr = String::from_utf8_lossy(&no_color_out.stderr);
    assert!(no_color_out.status.success(), "no-color swarm failed:\n{no_color_stderr}");
    assert!(
        !no_color_stderr.contains("\x1b["),
        "NO_COLOR=1 must disable ANSI colour codes on stderr"
    );
}
