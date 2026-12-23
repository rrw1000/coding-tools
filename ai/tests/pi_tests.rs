use ai::isolate::config::{BackendKind, Config, ToolName, DEFAULT_CONFIG_YAML};
use ai::isolate::image::{generate_dockerfile, ISOLATE_PI_BIN_PATH, ISOLATE_PI_LABEL};
use ai::isolate::runner::{
    build_invocation, resolve_docker_target, HostContext, InvocationOverrides,
};
use ai::mcp::ssh_server::{
    resolve_server_auth_header_and_prefix, spawn_ssh_mcp_server, SshMcpConfig,
};
use ai::mcp::{
    build_pi_mcp_config_json, interpolate_pi_mcp_string, pi_mcp_config_path,
    prepare_mcp_forwarding_with_pi_host, resolve_host_pi_mcp_passthrough, resolve_mcp_servers,
    McpServerConfig, MCP_SOCKET_CONTAINER_DIR, MCP_TUNNEL_BASE_PORT,
};
use ai::project::load_project;
use ai::swarm::{build_agent_command_args, validate_agent_command};
use ai::usage::{parse_agent_output, AgentStreamParser, SwarmTokenReport, TokenUsage};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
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
            "pi-test-{prefix}-{nanos}-{}",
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

fn make_ctx(tmp: &Path, extra_env: &[(&str, &str)]) -> (HostContext, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(bin_dir.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
    env_vars.insert("TERM".to_string(), "xterm-256color".to_string());
    for (k, v) in extra_env {
        env_vars.insert((*k).to_string(), (*v).to_string());
    }

    let ctx = HostContext {
        uid: 1000,
        gid: 1000,
        home: home.clone(),
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty: false,
        path_env: Some(bin_dir.into_os_string()),
        env_vars,
        host_non_private_ips: vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))],
        kvm_gid: None,
    };
    (ctx, home)
}

fn make_fake_ssh(dir: &Path) -> (PathBuf, PathBuf) {
    let key_file = dir.join("id_ed25519");
    fs::write(&key_file, "FAKE-SSH-PRIVATE-KEY\n").unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();

    let fake_ssh = dir.join("fake-ssh");
    let script = r#"#!/bin/sh
cmd=""
for arg in "$@"; do
    cmd="$arg"
done
printf 'executed=%s\n' "$cmd"
"#;
    fs::write(&fake_ssh, script).unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();
    (key_file, fake_ssh)
}

fn init_git_repo(repo: &Path) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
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
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "# pi test repo\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);
}

#[test]
fn pi_is_configured_in_default_config_dockerfile_and_command_validation() {
    assert_eq!(ToolName::from_command("agy"), ToolName::Agy);
    assert_eq!(ToolName::from_command("pi"), ToolName::Pi);
    assert_eq!(ToolName::from_command("bash"), ToolName::Other);
    assert!(ToolName::Agy.is_agent());
    assert!(ToolName::Pi.is_agent());
    assert!(!ToolName::Other.is_agent());
    assert!(ToolName::Agy.default_writable_home());
    assert!(ToolName::Pi.default_writable_home());
    assert!(!ToolName::Other.default_writable_home());
    assert!(ToolName::Agy.default_mount_host_bin());
    assert!(!ToolName::Pi.default_mount_host_bin());
    assert!(ToolName::Other.default_mount_host_bin());
    assert_eq!(ToolName::Agy.as_str(), Some("agy"));
    assert_eq!(ToolName::Pi.as_str(), Some("pi"));
    assert_eq!(ToolName::Other.as_str(), None);

    validate_agent_command("agy").unwrap();
    validate_agent_command("pi").unwrap();
    assert!(validate_agent_command("bash").is_err());
    assert!(validate_agent_command("unknown").is_err());

    let pi_args = build_agent_command_args("pi", "implement feature").unwrap();
    assert_eq!(
        pi_args,
        vec!["--mode", "json", "--no-session", "--print", "implement feature"]
    );

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let pi_cfg = cfg
        .commands
        .get("pi")
        .expect("DEFAULT_CONFIG_YAML must define 'pi'");
    assert_eq!(pi_cfg.bin, "pi");
    assert_eq!(pi_cfg.container_bin.as_deref(), Some(ISOLATE_PI_BIN_PATH));
    assert_eq!(pi_cfg.mount_host_bin, Some(false));
    assert_eq!(pi_cfg.writable_home, Some(true));

    let dockerfile = generate_dockerfile("ubuntu:26.04");
    assert!(dockerfile.contains(&format!("{ISOLATE_PI_LABEL}=\"1\"")));
    assert!(dockerfile.contains("@earendil-works/pi-coding-agent"));
    assert!(dockerfile.contains("pi --version"));
}

#[test]
fn pi_docker_and_bwrap_invocations_isolate_home_copy_config_and_handle_node_packages() {
    let tmp = TempDir::new("pi-isolate");
    let external_adc = tmp.path().join("gcp-adc.json");
    fs::write(&external_adc, r#"{"type":"authorized_user"}"#).unwrap();

    let (ctx, home) = make_ctx(
        tmp.path(),
        &[
            ("ANTHROPIC_API_KEY", "sk-ant-test-key"),
            ("OPENAI_API_KEY", "sk-openai-test-key"),
            (
                "GOOGLE_APPLICATION_CREDENTIALS",
                external_adc.to_str().unwrap(),
            ),
        ],
    );

    // Note: no host `pi` binary exists yet — Docker must NOT require host `pi` when mount_host_bin is false!
    let pi_agent_dir = home.join(".pi/agent");
    fs::create_dir_all(&pi_agent_dir).unwrap();
    fs::write(pi_agent_dir.join("settings.json"), r#"{"defaultProvider":"anthropic"}"#).unwrap();
    fs::write(pi_agent_dir.join("auth.json"), r#"{"anthropic":{"type":"api_key"}}"#).unwrap();

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let target = resolve_docker_target(&cfg, "pi", &InvocationOverrides::default())
        .unwrap()
        .unwrap();
    assert!(target.require_pi);
    assert!(target.block_local_network);

    let docker_inv = build_invocation(
        &cfg,
        "pi",
        &["--version".to_string()],
        &InvocationOverrides::default(),
        &ctx,
    )
    .unwrap();
    assert_eq!(docker_inv.program, "docker");

    // Must mount writable tmpfs $HOME and copy ~/.pi/agent read-only via staging (never RW mount).
    let expected_tmpfs = format!("{}:rw,uid=1000,gid=1000,mode=0700", home.display());
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["--tmpfs", &expected_tmpfs]));
    let pi_seed_ro = format!(
        "{}:/run/isolate-seed/0:ro",
        fs::canonicalize(&pi_agent_dir).unwrap().display()
    );
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-v", &pi_seed_ro]));
    // Must NOT bind-mount a host binary onto /usr/local/bin/pi.
    assert!(!docker_inv
        .args
        .iter()
        .any(|a| a.ends_with(":/usr/local/bin/pi:ro")));
    // Must forward provider API keys and external ADC file read-only.
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-e", "ANTHROPIC_API_KEY=sk-ant-test-key"]));
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-e", "OPENAI_API_KEY=sk-openai-test-key"]));
    let adc_ro = format!(
        "{}:{}:ro",
        fs::canonicalize(&external_adc).unwrap().display(),
        external_adc.display()
    );
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &adc_ro]));

    let sh_idx = docker_inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected startup /bin/sh wrapper");
    assert_eq!(
        &docker_inv.args[sh_idx + 3..],
        ["isolate-init", "/usr/local/bin/pi", "--version"]
    );

    // Must reject using $HOME directly as target directory for pi.
    let home_ctx = ctx.clone().with_workdir(&home).unwrap();
    let err = build_invocation(&cfg, "pi", &[], &InvocationOverrides::default(), &home_ctx)
        .unwrap_err();
    assert!(err.to_string().contains("cannot use HOME"));

    // For bwrap with an npm-packaged `pi` inside `node_modules`, ro-bind `node_modules` and
    // execute the canonical JS path directly so relative ES module imports resolve cleanly!
    let npm_pkg_dist = home.join(".npm-global/lib/node_modules/@earendil-works/pi-coding-agent/dist");
    fs::create_dir_all(&npm_pkg_dist).unwrap();
    let cli_js = npm_pkg_dist.join("cli.js");
    fs::write(&cli_js, "#!/usr/bin/env node\nconsole.log('pi');\n").unwrap();
    fs::set_permissions(&cli_js, fs::Permissions::from_mode(0o755)).unwrap();
    let npm_bin_dir = home.join(".npm-global/bin");
    fs::create_dir_all(&npm_bin_dir).unwrap();
    std::os::unix::fs::symlink(&cli_js, npm_bin_dir.join("pi")).unwrap();

    let mut bwrap_ctx = ctx.clone();
    bwrap_ctx.path_env = Some(npm_bin_dir.into_os_string());
    let bwrap_inv = build_invocation(
        &cfg,
        "pi",
        &["--help".to_string()],
        &InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            ..InvocationOverrides::default()
        },
        &bwrap_ctx,
    )
    .unwrap();
    assert_eq!(bwrap_inv.program, "bwrap");
    let canonical_nm = fs::canonicalize(home.join(".npm-global/lib/node_modules")).unwrap();
    let canonical_cli = fs::canonicalize(&cli_js).unwrap();
    assert!(bwrap_inv.args.windows(3).any(|w| {
        w == [
            "--ro-bind",
            &canonical_nm.display().to_string(),
            &canonical_nm.display().to_string(),
        ]
    }));
    let bwrap_sh_idx = bwrap_inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected startup /bin/sh wrapper for bwrap");
    assert_eq!(
        &bwrap_inv.args[bwrap_sh_idx + 3..],
        ["isolate-init", &canonical_cli.display().to_string(), "--help"]
    );
}

#[test]
fn pi_stream_parser_streams_text_deltas_sums_multi_turn_usage_and_extracts_errors() {
    let lines = [
        r#"{"type":"session","id":"pi-sess-42","version":3,"timestamp":"2026-12-23T00:00:00Z","cwd":"/repo"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"turn_start"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Inspecting files"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Inspecting files"}],"usage":{"input":1000,"output":60,"cacheRead":200,"cacheWrite":0,"reasoning":15,"totalTokens":1260},"stopReason":"tool_use"}}"#,
        r#"{"type":"tool_execution_start","toolName":"read"}"#,
        r#"{"type":"tool_execution_end","toolName":"read"}"#,
        r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"Inspecting files"}],"usage":{"input":1000,"output":60,"cacheRead":200,"cacheWrite":0,"reasoning":15,"totalTokens":1260},"stopReason":"tool_use"},"toolResults":[]}"#,
        r#"{"type":"turn_start"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"All tests pass.\n<ai_agent_status>\n<done>true</done>\n<summary>Done</summary>\n<commit_message>feat: done</commit_message>\n</ai_agent_status>\n"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"All tests pass.\n<ai_agent_status>\n<done>true</done>\n<summary>Done</summary>\n<commit_message>feat: done</commit_message>\n</ai_agent_status>\n"}],"usage":{"input":1400,"output":90,"cacheRead":800,"cacheWrite":0,"reasoning":25,"totalTokens":2290},"stopReason":"stop"}}"#,
        r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"All tests pass."}],"usage":{"input":1400,"output":90,"cacheRead":800,"cacheWrite":0,"reasoning":25,"totalTokens":2290},"stopReason":"stop"},"toolResults":[]}"#,
        r#"{"type":"agent_end","messages":[{"role":"assistant","usage":{"input":1000,"output":60,"cacheRead":200,"reasoning":15,"totalTokens":1260}},{"role":"assistant","usage":{"input":1400,"output":90,"cacheRead":800,"reasoning":25,"totalTokens":2290}}]}"#,
    ];

    let mut parser = AgentStreamParser::new();
    let mut streamed = Vec::new();
    for line in &lines {
        parser.push_line(line, |t| streamed.push(t.to_string()));
    }
    let raw = lines.join("\n");
    let out = parser.finish(&raw, |t| streamed.push(t.to_string()));

    assert_eq!(out.conversation_id.as_deref(), Some("pi-sess-42"));
    assert_eq!(out.num_turns, Some(2));
    assert_eq!(
        streamed[0],
        "Inspecting files"
    );
    assert_eq!(streamed[1], "All tests pass.");
    assert!(out.text.contains("Inspecting files\nAll tests pass."));
    assert!(out.text.contains("<commit_message>feat: done</commit_message>"));
    // Sum of turn 1 + turn 2 (NOT double-counted from turn_end or agent_end).
    assert_eq!(
        out.usage,
        Some(TokenUsage {
            input_tokens: 2400,
            output_tokens: 150,
            thinking_tokens: 40,
            cache_read_tokens: 1000,
            total_tokens: 3550,
        })
    );

    // Non-streaming fallback (agent_end only, no message_update or message_end).
    let agent_end_only = r#"{"type":"session","id":"pi-fallback"}
{"type":"agent_end","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":"Final answer"}],"usage":{"input":300,"output":20,"cacheRead":50,"totalTokens":370},"stopReason":"stop"}]}"#;
    let mut fallback_lines = Vec::new();
    let fallback_out = AgentStreamParser::new()
        .finish(agent_end_only, |l| fallback_lines.push(l.to_string()));
    assert_eq!(fallback_lines, vec!["Final answer"]);
    assert_eq!(fallback_out.text, "Final answer");
    assert_eq!(fallback_out.usage.unwrap().total_tokens, 370);

    // Error extraction from stopReason=error / errorMessage.
    let err_stream = r#"{"type":"session","id":"pi-err"}
{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"provider rate limit exceeded"}}"#;
    let err_out = parse_agent_output(err_stream);
    assert_eq!(
        err_out.error.as_deref(),
        Some("provider rate limit exceeded")
    );
}

#[test]
fn pi_mcp_json_builder_interpolation_and_host_passthrough_tunneling() {
    let env = BTreeMap::from([
        ("DOCS_TOKEN".to_string(), "tok-docs-123".to_string()),
        ("SSH_KEY".to_string(), "tok-ssh-456".to_string()),
    ]);
    assert_eq!(
        interpolate_pi_mcp_string("Bearer ${DOCS_TOKEN}", &env),
        ("Bearer tok-docs-123".to_string(), true)
    );
    assert_eq!(
        interpolate_pi_mcp_string("Bearer $env:SSH_KEY", &env),
        ("Bearer tok-ssh-456".to_string(), true)
    );
    assert_eq!(
        interpolate_pi_mcp_string("Bearer ${MISSING_VAR}", &env),
        ("Bearer ${MISSING_VAR}".to_string(), false)
    );
    assert_eq!(
        interpolate_pi_mcp_string("plain $100 value", &env),
        ("plain $100 value".to_string(), false)
    );

    let tmp = TempDir::new("pi-mcp-unit");
    let (ctx, home) = make_ctx(
        tmp.path(),
        &[
            ("DOCS_TOKEN", "secret-docs-token"),
            ("LOCAL_KEY", "secret-local-key"),
            ("PROJ_KEY", "secret-proj-key"),
        ],
    );

    // Create host ~/.pi/agent/mcp.json with loopback, remote, disabled, and stdio servers.
    let pi_agent_dir = home.join(".pi/agent");
    fs::create_dir_all(&pi_agent_dir).unwrap();
    fs::write(
        pi_agent_dir.join("mcp.json"),
        r#"{
  "$schema": "https://pi.dev/schemas/mcp.schema.json",
  "mcpServers": {
    "host-local": {
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {
        "Authorization": "Bearer ${LOCAL_KEY}"
      },
      "description": "Host local server"
    },
    "host-remote": {
      "url": "https://docs.example.com/mcp",
      "headers": {
        "Authorization": "Bearer $env:DOCS_TOKEN"
      }
    },
    "host-disabled": {
      "url": "http://127.0.0.1:9999/mcp",
      "enabled": false
    },
    "stdio-fs": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    }
  }
}"#,
    )
    .unwrap();

    assert_eq!(pi_mcp_config_path(&ctx), pi_agent_dir.join("mcp.json"));

    // Resolve host Pi MCP passthrough for Docker with block_local_network=true.
    let pi_host = resolve_host_pi_mcp_passthrough(
        &ctx,
        BackendKind::Docker,
        true,
        MCP_TUNNEL_BASE_PORT,
        &BTreeSet::new(),
    )
    .unwrap()
    .expect("expected host pi mcp.json passthrough");

    assert_eq!(pi_host.tunnels.len(), 1);
    assert_eq!(pi_host.tunnels[0].name, "host-local");
    assert_eq!(pi_host.tunnels[0].tunnel_port, MCP_TUNNEL_BASE_PORT);

    let transformed: Value = serde_json::from_str(&pi_host.transformed_json).unwrap();
    assert_eq!(
        transformed["$schema"],
        "https://pi.dev/schemas/mcp.schema.json"
    );
    assert_eq!(
        transformed["mcpServers"]["host-local"]["url"],
        format!("http://127.0.0.1:{MCP_TUNNEL_BASE_PORT}/mcp")
    );
    assert_eq!(
        transformed["mcpServers"]["host-local"]["headers"]["Authorization"],
        "Bearer secret-local-key"
    );
    assert_eq!(
        transformed["mcpServers"]["host-remote"]["headers"]["Authorization"],
        "Bearer secret-docs-token"
    );
    assert_eq!(
        transformed["mcpServers"]["host-disabled"]["url"],
        "http://127.0.0.1:9999/mcp"
    );
    assert_eq!(transformed["mcpServers"]["stdio-fs"]["command"], "npx");

    // Merging project-level MCP servers uses Pi's native schema (`url`, `headers`, `enabled`, `description`).
    let proj_servers = vec![McpServerConfig {
        name: "proj-api".to_string(),
        url: "https://api.example.com/mcp".to_string(),
        api_key_env: "PROJ_KEY".to_string(),
        auth_header: Some("X-API-Key".to_string()),
        auth_prefix: None,
        headers: BTreeMap::from([("X-Env".to_string(), "test".to_string())]),
        description: Some("Project API".to_string()),
    }];
    let resolved_proj =
        resolve_mcp_servers(&proj_servers, &ctx, BackendKind::Docker, true).unwrap();
    let merged_raw =
        build_pi_mcp_config_json(Some(&pi_host.transformed_json), &resolved_proj).unwrap();
    let merged: Value = serde_json::from_str(&merged_raw).unwrap();
    assert_eq!(
        merged["mcpServers"]["proj-api"]["url"],
        "https://api.example.com/mcp"
    );
    assert!(merged["mcpServers"]["proj-api"].get("serverUrl").is_none());
    assert_eq!(
        merged["mcpServers"]["proj-api"]["headers"]["X-API-Key"],
        "secret-proj-key"
    );
    assert_eq!(merged["mcpServers"]["proj-api"]["headers"]["X-Env"], "test");
    assert_eq!(merged["mcpServers"]["proj-api"]["enabled"], true);
    assert_eq!(merged["mcpServers"]["proj-api"]["description"], "Project API");
    assert_eq!(merged["mcpServers"]["stdio-fs"]["command"], "npx");

    // Staging writes 0600 pi_mcp.json and cleans up on drop.
    let staged = prepare_mcp_forwarding_with_pi_host(&resolved_proj, Some(&pi_host), &ctx)
        .unwrap()
        .unwrap();
    let pi_cfg_path = staged.staged_pi_config_path().unwrap().to_path_buf();
    let mode = fs::metadata(&pi_cfg_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let staging_dir = pi_cfg_path.parent().unwrap().to_path_buf();
    drop(staged);
    assert!(!staging_dir.exists());
}

#[test]
fn cli_isolate_and_agent_e2e_support_pi_with_host_mcp_passthrough_and_outdated_image_check() {
    let tmp = TempDir::new("pi-isolate-agent-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let fake_bin = tmp.path().join("fake-bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    init_git_repo(&repo);

    // Start a real SSH MCP server and configure it in host ~/.pi/agent/mcp.json!
    let (key_file, fake_ssh) = make_fake_ssh(tmp.path());
    let secret_key = "pi-host-mcp-secret-321";
    let (auth_header, auth_prefix) = resolve_server_auth_header_and_prefix(None, None);
    let ssh_server = spawn_ssh_mcp_server(SshMcpConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ssh_key_file: key_file,
        ssh_user: "piuser".to_string(),
        ssh_host: "198.51.100.88".to_string(),
        ssh_port: 22,
        api_key: secret_key.to_string(),
        auth_header,
        auth_prefix,
        default_timeout_secs: 5,
        max_timeout_secs: 10,
        connect_timeout_secs: 5,
        strict_host_key_checking: "accept-new".to_string(),
        known_hosts_file: None,
        ssh_bin: fake_ssh,
    })
    .unwrap();

    let pi_agent_dir = home.join(".pi/agent");
    fs::create_dir_all(&pi_agent_dir).unwrap();
    fs::write(
        pi_agent_dir.join("mcp.json"),
        format!(
            r#"{{
  "mcpServers": {{
    "host-ssh": {{
      "url": "{}",
      "headers": {{
        "Authorization": "Bearer ${{PI_HOST_SSH_KEY}}"
      }}
    }}
  }}
}}"#,
            ssh_server.mcp_url()
        ),
    )
    .unwrap();

    let ai_bin = env!("CARGO_BIN_EXE_ai");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.display());

    // 1. `ai isolate --dry-run <repo> pi --version` tunnels host mcp.json and NEVER leaks the secret!
    let dry_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PI_HOST_SSH_KEY", secret_key)
        .args(["isolate", "--dry-run", repo.to_str().unwrap(), "pi", "--version"])
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    let dry_stderr = String::from_utf8_lossy(&dry_out.stderr);
    assert!(dry_stdout.contains("/usr/local/bin/pi --version"));
    assert!(dry_stdout.contains(MCP_SOCKET_CONTAINER_DIR));
    assert!(dry_stdout.contains("mcp-tunnel.js"));
    assert!(!dry_stdout.contains(secret_key) && !dry_stderr.contains(secret_key));

    // 2. Fake docker WITHOUT `ai.isolate.pi` label causes actionable `ai rebuild` error for `pi`.
    let fake_docker = fake_bin.join("docker");
    let outdated_docker = r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{"Id":"sha256:old","Config":{"Labels":{"ai.isolate.net_init":"1","ai.isolate.comms":"1"}}}]'
    exit 0
fi
exit 1
"#;
    fs::write(&fake_docker, outdated_docker).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let outdated_res = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("PI_HOST_SSH_KEY", secret_key)
        .args(["isolate", repo.to_str().unwrap(), "pi", "--version"])
        .output()
        .unwrap();
    assert!(!outdated_res.status.success());
    let outdated_err = String::from_utf8_lossy(&outdated_res.stderr);
    assert!(
        outdated_err.contains("Pi coding agent") && outdated_err.contains("ai rebuild"),
        "unexpected stderr: {outdated_err}"
    );

    // 3. Fake docker WITH `ai.isolate.pi` verifies live `ai agent --command pi` receives staged
    //    `pi_mcp.json`, makes a real authenticated MCP call through `/run/isolate-mcp/0.sock`,
    //    and streams Pi `--mode json` JSONL with token usage!
    let verify_log = tmp.path().join("agent-pi-mcp.log");
    let live_docker = format!(
        r#"#!/usr/bin/env node
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const verifyLog = {verify_log:?};
const secretKey = {secret_key:?};
const args = process.argv.slice(2);

if (args[0] === 'image' && args[1] === 'inspect') {{
  process.stdout.write('[{{"Id":"sha256:ok","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1","ai.isolate.pi":"1"}}}}}}]\n');
  process.exit(0);
}}

for (const a of args) {{
  if (a.includes(secretKey)) {{
    process.stderr.write('SECURITY FAILURE: secret leaked in CLI args!\n');
    process.exit(99);
  }}
}}

let piMcpHostPath = null;
let mcpSockDir = null;
for (let i = 0; i < args.length; i++) {{
  if (args[i] === '-v' && args[i + 1]) {{
    const spec = args[i + 1];
    if (spec.endsWith(':/run/isolate-mcp')) {{
      mcpSockDir = spec.slice(0, -':/run/isolate-mcp'.length);
    }}
    if (spec.includes('pi_mcp.json:/run/isolate-seed/')) {{
      piMcpHostPath = spec.split(':')[0];
    }}
  }}
}}

if (!piMcpHostPath || !mcpSockDir) {{
  process.stderr.write('MISSING pi_mcp.json or /run/isolate-mcp mount\n');
  process.exit(98);
}}

// Verify Pi CLI args (--mode json --no-session --print <prompt>)
const joined = args.join(' ');
if (!joined.includes('/usr/local/bin/pi --mode json --no-session --print')) {{
  process.stderr.write(`UNEXPECTED pi args: ${{joined}}\n`);
  process.exit(97);
}}

const cfg = JSON.parse(fs.readFileSync(piMcpHostPath, 'utf8'));
const srv = cfg.mcpServers['host-ssh'];
if (!srv.url.startsWith('http://127.0.0.1:19100/')) {{
  process.stderr.write(`UNEXPECTED rewritten url: ${{srv.url}}\n`);
  process.exit(96);
}}

const payload = JSON.stringify({{
  jsonrpc: '2.0',
  id: 1,
  method: 'tools/call',
  params: {{ name: 'ssh_exec', arguments: {{ command: 'pi-agent-check' }} }}
}});

const req = http.request({{
  socketPath: path.join(mcpSockDir, '0.sock'),
  path: '/mcp',
  method: 'POST',
  headers: {{
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(payload),
    'Authorization': srv.headers.Authorization
  }}
}}, (res) => {{
  const chunks = [];
  res.on('data', (c) => chunks.push(c));
  res.on('end', () => {{
    const body = Buffer.concat(chunks).toString('utf8');
    if (res.statusCode !== 200 || !body.includes('executed=pi-agent-check')) {{
      process.stderr.write(`MCP call failed: ${{res.statusCode}} ${{body}}\n`);
      process.exit(95);
    }}
    fs.writeFileSync(verifyLog, 'pi-agent-mcp-ok\n');
    const resp = 'Verified MCP via pi.\n<ai_agent_status>\n<done>true</done>\n<summary>Completed pi task with MCP</summary>\n<next_steps></next_steps>\n<commit_message>feat: pi task complete</commit_message>\n</ai_agent_status>\n';
    process.stdout.write(JSON.stringify({{ type: 'session', id: 'pi-agent-1', version: 3 }}) + '\n');
    process.stdout.write(JSON.stringify({{ type: 'message_update', assistantMessageEvent: {{ type: 'text_delta', contentIndex: 0, delta: resp }} }}) + '\n');
    process.stdout.write(JSON.stringify({{ type: 'message_end', message: {{ role: 'assistant', content: [{{ type: 'text', text: resp }}], usage: {{ input: 500, output: 75, cacheRead: 100, reasoning: 10, totalTokens: 675 }}, stopReason: 'stop' }} }}) + '\n');
    process.stdout.write(JSON.stringify({{ type: 'agent_end', messages: [] }}) + '\n');
    process.exit(0);
  }});
}});
req.on('error', (e) => {{ process.stderr.write(String(e)); process.exit(94); }});
req.write(payload);
req.end();
"#,
        verify_log = verify_log.to_string_lossy(),
        secret_key = secret_key
    );
    fs::write(&fake_docker, live_docker).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let agent_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("PI_HOST_SSH_KEY", secret_key)
        .args([
            "agent",
            "--no-prompt",
            "--command",
            "pi",
            repo.to_str().unwrap(),
            "Run MCP check",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&agent_out.stdout);
    let stderr = String::from_utf8_lossy(&agent_out.stderr);
    assert!(
        agent_out.status.success(),
        "ai agent --command pi failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(fs::read_to_string(&verify_log).unwrap().trim(), "pi-agent-mcp-ok");
    assert!(stdout.contains("Tokens: total=675 (input=500, output=75, thinking=10, cache_read=100)"));
    assert!(stdout.contains("Completed pi task with MCP"));
    assert!(!stdout.contains(secret_key) && !stderr.contains(secret_key));

    ssh_server.shutdown();
}

#[test]
fn cli_swarm_and_review_e2e_run_pi_with_project_mcp_passthrough_and_token_reporting() {
    let tmp = TempDir::new("pi-swarm-review-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let fake_bin = tmp.path().join("fake-bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    init_git_repo(&repo);

    let (key_file, fake_ssh) = make_fake_ssh(tmp.path());
    let secret_key = "pi-swarm-secret-987";
    let (auth_header, auth_prefix) = resolve_server_auth_header_and_prefix(None, None);
    let ssh_server = spawn_ssh_mcp_server(SshMcpConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ssh_key_file: key_file,
        ssh_user: "swarmpi".to_string(),
        ssh_host: "198.51.100.99".to_string(),
        ssh_port: 22,
        api_key: secret_key.to_string(),
        auth_header,
        auth_prefix,
        default_timeout_secs: 5,
        max_timeout_secs: 10,
        connect_timeout_secs: 5,
        strict_host_key_checking: "accept-new".to_string(),
        known_hosts_file: None,
        ssh_bin: fake_ssh,
    })
    .unwrap();

    let project_yaml = repo.join("project.yaml");
    fs::write(
        &project_yaml,
        format!(
            r#"name: pi-swarm-demo
cwd: .
commdir: ./comms
prompt: Verify Pi swarm and review with MCP
limits:
  max_concurrent_agents: 1
  max_total_agents: 2
coordinator:
  name: coordinator
  command: pi
  max_iterations: 4
agents:
  - name: coder
    count: 1
    command: pi
    max_iterations: 2
    prompt: Verify remote SSH MCP using pi
mcp_servers:
  - name: remote-ssh
    url: {}
    api_key_env: PI_SWARM_SSH_KEY
    description: Execute remote commands over SSH
"#,
            ssh_server.mcp_url()
        ),
    )
    .unwrap();

    // Also verify mixed agy + pi project YAML resolves cleanly.
    let mixed_yaml = repo.join("mixed.yaml");
    fs::write(
        &mixed_yaml,
        r#"name: mixed-demo
cwd: .
commdir: ./comms
prompt: Mixed agent swarm
coordinator:
  name: lead
  command: agy
agents:
  - name: coder
    count: 1
    command: pi
    prompt: Code with pi
  - name: reviewer
    count: 1
    command: agy
    readonly: true
    prompt: Review with agy
"#,
    )
    .unwrap();
    let loaded_mixed = load_project(&mixed_yaml, &home).unwrap();
    let mixed_spec = loaded_mixed
        .resolve_swarm_spec(None, None, None, 5, None)
        .unwrap();
    assert_eq!(mixed_spec.coordinator.command, "agy");
    assert_eq!(mixed_spec.roles[0].command, "pi");
    assert_eq!(mixed_spec.roles[1].command, "agy");

    let verify_log = tmp.path().join("pi-swarm-mcp.log");
    let coord_turn_file = tmp.path().join("coord-turn.txt");
    let token_report_file = tmp.path().join("pi-tokens.json");
    let fake_docker = fake_bin.join("docker");

    let docker_script = format!(
        r#"#!/usr/bin/env node
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const verifyLog = {verify_log:?};
const coordTurnFile = {coord_turn_file:?};
const secretKey = {secret_key:?};
const args = process.argv.slice(2);

if (args[0] === 'image' && args[1] === 'inspect') {{
  process.stdout.write('[{{"Id":"sha256:iso","Config":{{"Labels":{{"ai.isolate.net_init":"1","ai.isolate.comms":"1","ai.isolate.pi":"1"}}}}}}]\n');
  process.exit(0);
}}
if (args[0] === 'stop' || args[0] !== 'run') {{
  process.exit(0);
}}

// Comms server container
if (args.includes('/usr/local/sbin/isolate-comms-server')) {{
  let sockDir = null;
  for (let i = 0; i < args.length; i++) {{
    if (args[i] === '-v' && args[i + 1] && args[i + 1].endsWith(':/run/isolate-comms')) {{
      sockDir = args[i + 1].slice(0, -':/run/isolate-comms'.length);
    }}
  }}
  const srv = http.createServer((req, res) => {{
    res.writeHead(200, {{ 'Content-Type': 'application/json' }});
    res.end(JSON.stringify({{ ok: true }}));
  }});
  srv.listen(path.join(sockDir, 'comms.sock'));
  process.on('SIGTERM', () => srv.close(() => process.exit(0)));
  process.on('SIGINT', () => srv.close(() => process.exit(0)));
  return;
}}

for (const a of args) {{
  if (a.includes(secretKey)) {{
    process.stderr.write('SECURITY FAILURE: secret leaked!\n');
    process.exit(99);
  }}
}}

const joined = args.join(' ');
if (!joined.includes('/usr/local/bin/pi --mode json --no-session --print')) {{
  process.stderr.write(`Expected pi invocation, got: ${{joined}}\n`);
  process.exit(98);
}}

let agentName = '';
let agentRole = 'worker';
let piMcpHostPath = null;
let mcpSockDir = null;
for (let i = 0; i < args.length; i++) {{
  if (args[i] === '-e' && args[i + 1]) {{
    if (args[i + 1].startsWith('ISOLATE_AGENT_NAME=')) agentName = args[i + 1].slice('ISOLATE_AGENT_NAME='.length);
    if (args[i + 1].startsWith('ISOLATE_SWARM_ROLE=')) agentRole = args[i + 1].slice('ISOLATE_SWARM_ROLE='.length);
  }}
  if (args[i] === '-v' && args[i + 1]) {{
    const spec = args[i + 1];
    if (spec.endsWith(':/run/isolate-mcp')) mcpSockDir = spec.slice(0, -':/run/isolate-mcp'.length);
    if (spec.includes('pi_mcp.json:/run/isolate-seed/')) piMcpHostPath = spec.split(':')[0];
  }}
}}

if (!piMcpHostPath || !mcpSockDir) {{
  process.stderr.write(`MISSING pi_mcp.json or /run/isolate-mcp for ${{agentName}}\n`);
  process.exit(97);
}}

const piCfg = JSON.parse(fs.readFileSync(piMcpHostPath, 'utf8'));
const srv = piCfg.mcpServers['remote-ssh'];
if (!srv || !srv.url || srv.serverUrl || srv.enabled !== true) {{
  process.stderr.write(`INVALID Pi mcp.json schema: ${{JSON.stringify(srv)}}\n`);
  process.exit(96);
}}

const payload = JSON.stringify({{
  jsonrpc: '2.0',
  id: 1,
  method: 'tools/call',
  params: {{ name: 'ssh_exec', arguments: {{ command: `pi-${{agentName}}` }} }}
}});

const req = http.request({{
  socketPath: path.join(mcpSockDir, '0.sock'),
  path: '/mcp',
  method: 'POST',
  headers: {{
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(payload),
    'Authorization': srv.headers.Authorization
  }}
}}, (res) => {{
  const chunks = [];
  res.on('data', (c) => chunks.push(c));
  res.on('end', () => {{
    const body = Buffer.concat(chunks).toString('utf8');
    if (res.statusCode !== 200 || !body.includes(`executed=pi-${{agentName}}`)) {{
      process.stderr.write(`MCP call failed for ${{agentName}}: ${{res.statusCode}} ${{body}}\n`);
      process.exit(95);
    }}
    fs.appendFileSync(verifyLog, `${{agentRole}}:${{agentName}}:pi-mcp-ok\n`);

    const isReview = joined.includes('<ai_review_status>');
    if (isReview) {{
      const revResp = 'Reviewed with pi.\n<ai_review_status>\n<done>true</done>\n<verdict>approve</verdict>\n<summary>Clean pi review</summary>\n<findings>No issues found.</findings>\n</ai_review_status>\n';
      process.stdout.write(JSON.stringify({{ type: 'session', id: 'pi-rev-1', version: 3 }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'message_end', message: {{ role: 'assistant', content: [{{ type: 'text', text: revResp }}], usage: {{ input: 400, output: 50, cacheRead: 25, reasoning: 5, totalTokens: 475 }}, stopReason: 'stop' }} }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'agent_end', messages: [] }}) + '\n');
      process.exit(0);
    }}

    if (agentRole === 'coordinator') {{
      let turn = 0;
      try {{ turn = parseInt(fs.readFileSync(coordTurnFile, 'utf8'), 10) || 0; }} catch (_) {{}}
      turn += 1;
      fs.writeFileSync(coordTurnFile, String(turn));
      const resp = turn === 1
        ? 'Starting pi coder\n<ai_coordinator_status>\n<done>false</done>\n<summary>Started coder</summary>\n<actions>\n- action: start\n  role: coder\n  task: check mcp\n</actions>\n<wait>all</wait>\n</ai_coordinator_status>\n'
        : 'All pi workers done\n<ai_coordinator_status>\n<done>true</done>\n<summary>Completed</summary>\n<actions>[]</actions>\n<wait>none</wait>\n</ai_coordinator_status>\n';
      process.stdout.write(JSON.stringify({{ type: 'session', id: `pi-coord-${{turn}}`, version: 3 }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'message_update', assistantMessageEvent: {{ type: 'text_delta', contentIndex: 0, delta: resp }} }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'message_end', message: {{ role: 'assistant', content: [{{ type: 'text', text: resp }}], usage: {{ input: 200, output: 30, cacheRead: 10, reasoning: 5, totalTokens: 240 }}, stopReason: 'stop' }} }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'agent_end', messages: [] }}) + '\n');
    }} else {{
      const resp = 'Pi worker verified MCP\n<ai_agent_status>\n<done>true</done>\n<summary>Verified SSH MCP from pi worker</summary>\n<commit_message>test: pi worker mcp</commit_message>\n</ai_agent_status>\n';
      process.stdout.write(JSON.stringify({{ type: 'session', id: 'pi-worker-1', version: 3 }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'message_end', message: {{ role: 'assistant', content: [{{ type: 'text', text: resp }}], usage: {{ input: 300, output: 40, cacheRead: 20, reasoning: 8, totalTokens: 360 }}, stopReason: 'stop' }} }}) + '\n');
      process.stdout.write(JSON.stringify({{ type: 'agent_end', messages: [] }}) + '\n');
    }}
    process.exit(0);
  }});
}});
req.on('error', (e) => {{ process.stderr.write(String(e)); process.exit(94); }});
req.write(payload);
req.end();
"#,
        verify_log = verify_log.to_string_lossy(),
        coord_turn_file = coord_turn_file.to_string_lossy(),
        secret_key = secret_key
    );
    fs::write(&fake_docker, docker_script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let ai_bin = env!("CARGO_BIN_EXE_ai");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.display());

    // 1. Run `ai swarm` with Pi coordinator + Pi worker + project MCP passthrough.
    let swarm_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("PI_SWARM_SSH_KEY", secret_key)
        .args([
            "swarm",
            "--no-prompt",
            "--token-report",
            token_report_file.to_str().unwrap(),
            project_yaml.to_str().unwrap(),
            "feature/pi-mcp",
        ])
        .output()
        .unwrap();
    let swarm_stdout = String::from_utf8_lossy(&swarm_out.stdout);
    let swarm_stderr = String::from_utf8_lossy(&swarm_out.stderr);
    assert!(
        swarm_out.status.success(),
        "pi swarm failed:\nstdout:\n{swarm_stdout}\nstderr:\n{swarm_stderr}"
    );
    assert!(!swarm_stdout.contains(secret_key) && !swarm_stderr.contains(secret_key));

    let verified = fs::read_to_string(&verify_log).unwrap();
    assert!(verified.contains("coordinator:coordinator:pi-mcp-ok"));
    assert!(verified.contains("worker:coder-1:pi-mcp-ok"));

    let report: SwarmTokenReport =
        serde_json::from_str(&fs::read_to_string(&token_report_file).unwrap()).unwrap();
    assert_eq!(report.total.invocations, 3);
    assert_eq!(report.invocations[0].command, "pi");
    assert_eq!(report.total.usage.input_tokens, 700);
    assert_eq!(report.total.usage.output_tokens, 100);
    assert_eq!(report.total.usage.thinking_tokens, 18);
    assert_eq!(report.total.usage.cache_read_tokens, 40);
    assert_eq!(report.total.usage.total_tokens, 840);

    // 2. Run `ai review --command pi` with project MCP passthrough.
    let rev_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("PI_SWARM_SSH_KEY", secret_key)
        .args([
            "review",
            "--command",
            "pi",
            project_yaml.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let rev_stdout = String::from_utf8_lossy(&rev_out.stdout);
    let rev_stderr = String::from_utf8_lossy(&rev_out.stderr);
    assert!(
        rev_out.status.success(),
        "pi review failed:\nstdout:\n{rev_stdout}\nstderr:\n{rev_stderr}"
    );
    assert!(rev_stdout.contains("Verdict: APPROVE"));
    assert!(rev_stdout.contains("Tokens: total=475 (input=400, output=50, thinking=5, cache_read=25)"));
    assert!(!rev_stdout.contains(secret_key) && !rev_stderr.contains(secret_key));
    let verified_after = fs::read_to_string(&verify_log).unwrap();
    assert!(verified_after.contains("worker:pi-swarm-demo:pi-mcp-ok"));

    ssh_server.shutdown();
}
