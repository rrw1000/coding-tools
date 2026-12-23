use ai::isolate::config::BackendKind;
use ai::isolate::runner::HostContext;
use ai::mcp::ssh_server::{
    constant_time_eq, resolve_server_auth_header_and_prefix, spawn_ssh_mcp_server, SshMcpConfig,
};
use ai::mcp::{
    build_mcp_config_json, parse_http_url, prepare_mcp_forwarding, resolve_mcp_servers,
    validate_mcp_servers, McpServerConfig, MCP_SOCKET_CONTAINER_DIR, MCP_TUNNEL_BASE_PORT,
};
use ai::project::load_project;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mcp-test-{prefix}-{nanos}-{}",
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
    let agy_bin = bin_dir.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho agy\n").unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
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

fn http_raw_exchange<S: Read + Write>(mut stream: S, request: &str) -> (u16, BTreeMap<String, String>, String) {
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("invalid HTTP response:\n{text}"));
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, body.to_string())
}

fn http_post_json<S: Read + Write>(
    stream: S,
    path: &str,
    auth_header: Option<(&str, &str)>,
    body: &Value,
) -> (u16, BTreeMap<String, String>, String) {
    let payload = serde_json::to_string(body).unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some((hk, hv)) = auth_header {
        req.push_str(&format!("{hk}: {hv}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    http_raw_exchange(stream, &req)
}

fn make_fake_ssh(dir: &Path) -> (PathBuf, PathBuf) {
    let key_file = dir.join("id_ed25519");
    fs::write(&key_file, "FAKE-SSH-PRIVATE-KEY\n").unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();

    let fake_ssh = dir.join("fake-ssh");
    let script = r#"#!/bin/sh
# Echo received args and execute special cases for testing.
# Last argument after `--` is the remote command.
cmd=""
all_args=""
for arg in "$@"; do
    all_args="$all_args|$arg"
    cmd="$arg"
done
case "$cmd" in
    sleep-long)
        sleep 10
        ;;
    fail-exit-7)
        echo "stdout-before-fail"
        echo "stderr-detail" >&2
        exit 7
        ;;
    *)
        printf 'args=%s\n' "$all_args"
        printf 'executed=%s\n' "$cmd"
        ;;
esac
"#;
    fs::write(&fake_ssh, script).unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();
    (key_file, fake_ssh)
}

#[test]
fn project_yaml_parses_and_validates_mcp_servers() {
    let tmp = TempDir::new("yaml-parse");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let yaml_path = tmp.path().join("project.yaml");
    fs::write(
        &yaml_path,
        r#"
name: demo
cwd: .
commdir: ./comms
prompt: Do work
mcp_servers:
  - name: remote-ssh
    url: http://127.0.0.1:8765/mcp
    api_key_env: SSH_MCP_API_KEY
    description: Execute commands on remote host
  - name: custom-api
    url: https://mcp.example.com:8443/v1/mcp
    api_key_env: CUSTOM_API_KEY
    auth_header: X-API-Key
    headers:
      X-Tenant: team-alpha
"#,
    )
    .unwrap();

    let loaded = load_project(&yaml_path, &home).unwrap();
    assert_eq!(loaded.mcp_servers.len(), 2);
    assert_eq!(loaded.mcp_servers[0].name, "remote-ssh");
    assert_eq!(loaded.mcp_servers[0].url, "http://127.0.0.1:8765/mcp");
    assert_eq!(loaded.mcp_servers[0].api_key_env, "SSH_MCP_API_KEY");
    assert_eq!(
        loaded.mcp_servers[0].description.as_deref(),
        Some("Execute commands on remote host")
    );
    assert_eq!(loaded.mcp_servers[1].auth_header.as_deref(), Some("X-API-Key"));
    assert_eq!(
        loaded.mcp_servers[1].headers.get("X-Tenant").map(String::as_str),
        Some("team-alpha")
    );

    // Invalid URLs and configs are rejected.
    assert!(parse_http_url("ftp://example.com/mcp").is_err());
    assert!(parse_http_url("http://user:pass@127.0.0.1:8765/mcp").is_err());
    assert!(parse_http_url("http://127.0.0.1:0/mcp").is_err());
    assert_eq!(parse_http_url("http://[::1]:8765/mcp").unwrap().host, "::1");

    // Duplicate server names rejected.
    let dup = vec![
        McpServerConfig {
            name: "dup".to_string(),
            url: "http://127.0.0.1:8765/mcp".to_string(),
            api_key_env: "KEY_A".to_string(),
            auth_header: None,
            auth_prefix: None,
            headers: BTreeMap::new(),
            description: None,
        },
        McpServerConfig {
            name: "dup".to_string(),
            url: "https://example.com/mcp".to_string(),
            api_key_env: "KEY_B".to_string(),
            auth_header: None,
            auth_prefix: None,
            headers: BTreeMap::new(),
            description: None,
        },
    ];
    assert!(validate_mcp_servers(&dup, "test").is_err());

    // Static header conflicting with auth_header rejected.
    let mut bad_headers = BTreeMap::new();
    bad_headers.insert("authorization".to_string(), "Bearer hardcoded".to_string());
    let conflict = vec![McpServerConfig {
        name: "bad".to_string(),
        url: "https://example.com/mcp".to_string(),
        api_key_env: "KEY_A".to_string(),
        auth_header: None,
        auth_prefix: None,
        headers: bad_headers,
        description: None,
    }];
    let err = validate_mcp_servers(&conflict, "test").unwrap_err();
    assert!(err.to_string().contains("conflicts with auth_header"));
}

#[test]
fn resolve_mcp_servers_validates_env_vars_and_routing_and_merges_config_json() {
    let tmp = TempDir::new("resolve-routing");
    let (ctx, _home) = make_ctx(
        tmp.path(),
        &[
            ("SSH_MCP_KEY", "secret-ssh-123"),
            ("REMOTE_API_KEY", "secret-remote-456"),
        ],
    );

    let servers = vec![
        McpServerConfig {
            name: "local-ssh".to_string(),
            url: "http://127.0.0.1:8765/mcp".to_string(),
            api_key_env: "SSH_MCP_KEY".to_string(),
            auth_header: None,
            auth_prefix: None,
            headers: BTreeMap::new(),
            description: Some("SSH runner".to_string()),
        },
        McpServerConfig {
            name: "lan-srv".to_string(),
            url: "http://192.168.1.50:9000/mcp".to_string(),
            api_key_env: "SSH_MCP_KEY".to_string(),
            auth_header: Some("X-API-Key".to_string()),
            auth_prefix: None,
            headers: BTreeMap::new(),
            description: None,
        },
        McpServerConfig {
            name: "public-api".to_string(),
            url: "https://mcp.example.com/mcp".to_string(),
            api_key_env: "REMOTE_API_KEY".to_string(),
            auth_header: None,
            auth_prefix: None,
            headers: BTreeMap::from([("X-Env".to_string(), "ci".to_string())]),
            description: None,
        },
    ];

    // Docker with local-network blocking tunnels loopback and private LAN IPs, but not public URLs.
    let resolved_docker =
        resolve_mcp_servers(&servers, &ctx, BackendKind::Docker, true).unwrap();
    assert_eq!(resolved_docker[0].tunnel_port, Some(MCP_TUNNEL_BASE_PORT));
    assert_eq!(
        resolved_docker[0].container_url,
        format!("http://127.0.0.1:{MCP_TUNNEL_BASE_PORT}/mcp")
    );
    assert_eq!(resolved_docker[0].auth_header, "Authorization");
    assert_eq!(resolved_docker[0].auth_header_value(), "Bearer secret-ssh-123");

    assert_eq!(resolved_docker[1].tunnel_port, Some(MCP_TUNNEL_BASE_PORT + 1));
    assert_eq!(resolved_docker[1].auth_header, "X-API-Key");
    assert_eq!(resolved_docker[1].auth_header_value(), "secret-ssh-123");

    assert_eq!(resolved_docker[2].tunnel_port, None);
    assert_eq!(resolved_docker[2].container_url, "https://mcp.example.com/mcp");
    assert_eq!(
        resolved_docker[2].auth_header_value(),
        "Bearer secret-remote-456"
    );

    // Bwrap shares host network so no tunnel is required.
    let resolved_bwrap =
        resolve_mcp_servers(&servers, &ctx, BackendKind::Bwrap, false).unwrap();
    assert!(resolved_bwrap.iter().all(|s| s.tunnel_port.is_none()));

    // Missing environment variable produces a clear error.
    let missing_env_servers = vec![McpServerConfig {
        name: "needs-key".to_string(),
        url: "https://mcp.example.com/mcp".to_string(),
        api_key_env: "MISSING_API_KEY_VAR".to_string(),
        auth_header: None,
        auth_prefix: None,
        headers: BTreeMap::new(),
        description: None,
    }];
    let missing_err =
        resolve_mcp_servers(&missing_env_servers, &ctx, BackendKind::Docker, true).unwrap_err();
    assert!(missing_err.to_string().contains("needs-key"));
    assert!(missing_err.to_string().contains("MISSING_API_KEY_VAR"));

    // Merging into existing host mcp_config.json preserves unrelated servers and sets project servers.
    let existing = r#"{"mcpServers":{"existing-local":{"command":"/bin/echo","args":["hi"]}}}"#;
    let merged_raw = build_mcp_config_json(Some(existing), &resolved_docker).unwrap();
    let merged: Value = serde_json::from_str(&merged_raw).unwrap();
    assert_eq!(merged["mcpServers"]["existing-local"]["command"], "/bin/echo");
    assert_eq!(
        merged["mcpServers"]["local-ssh"]["serverUrl"],
        format!("http://127.0.0.1:{MCP_TUNNEL_BASE_PORT}/mcp")
    );
    assert_eq!(
        merged["mcpServers"]["local-ssh"]["headers"]["Authorization"],
        "Bearer secret-ssh-123"
    );
    assert_eq!(
        merged["mcpServers"]["lan-srv"]["headers"]["X-API-Key"],
        "secret-ssh-123"
    );
    assert_eq!(
        merged["mcpServers"]["public-api"]["headers"]["X-Env"],
        "ci"
    );
}

#[test]
fn ssh_mcp_server_authenticates_executes_ssh_and_works_over_host_unix_tunnel() {
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));

    let tmp = TempDir::new("ssh-mcp-live");
    let (key_file, fake_ssh) = make_fake_ssh(tmp.path());
    let (auth_header, auth_prefix) = resolve_server_auth_header_and_prefix(None, None);

    let secret_key = "live-ssh-mcp-secret-999";
    let server = spawn_ssh_mcp_server(SshMcpConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ssh_key_file: key_file.clone(),
        ssh_user: "deploy".to_string(),
        ssh_host: "203.0.113.42".to_string(),
        ssh_port: 2222,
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

    // 1. Health endpoint responds 200 OK.
    let (status, _, health_body) = http_raw_exchange(
        TcpStream::connect(server.local_addr()).unwrap(),
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert!(health_body.contains("\"ok\":true"));

    // 2. Unauthenticated and wrong-key requests are rejected with 401.
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
    });
    let (status_no_auth, _, _) = http_post_json(
        TcpStream::connect(server.local_addr()).unwrap(),
        "/mcp",
        None,
        &init_req,
    );
    assert_eq!(status_no_auth, 401);

    let (status_bad_auth, _, _) = http_post_json(
        TcpStream::connect(server.local_addr()).unwrap(),
        "/mcp",
        Some(("Authorization", "Bearer wrong-key")),
        &init_req,
    );
    assert_eq!(status_bad_auth, 401);

    // 3. Stage MCP forwarding (Docker backend) so host-side Unix-socket tunnel proxies to `server`.
    let (ctx, _home) = make_ctx(tmp.path(), &[("SSH_MCP_KEY", secret_key)]);
    let mcp_cfg = vec![McpServerConfig {
        name: "remote-ssh".to_string(),
        url: server.mcp_url(),
        api_key_env: "SSH_MCP_KEY".to_string(),
        auth_header: None,
        auth_prefix: None,
        headers: BTreeMap::new(),
        description: None,
    }];
    let resolved = resolve_mcp_servers(&mcp_cfg, &ctx, BackendKind::Docker, true).unwrap();
    let staged = prepare_mcp_forwarding(&resolved, &ctx).unwrap().unwrap();

    // Verify file permissions (`0600`) and contents of staged mcp_config.json.
    let staged_cfg_path = staged.staged_config_path().to_path_buf();
    let mode = fs::metadata(&staged_cfg_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "staged mcp_config.json must be 0600");
    let staged_json: Value =
        serde_json::from_str(&fs::read_to_string(&staged_cfg_path).unwrap()).unwrap();
    let staged_auth = staged_json["mcpServers"]["remote-ssh"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(staged_auth, format!("Bearer {secret_key}"));

    let sock_dir = staged.sockets_dir().unwrap().to_path_buf();
    let host_sock = sock_dir.join("0.sock");
    assert!(host_sock.exists());

    // 4. Send real MCP Streamable HTTP requests THROUGH the Unix-socket tunnel!
    let (status_init, headers_init, body_init) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &init_req,
    );
    assert_eq!(status_init, 200);
    assert!(headers_init.contains_key("mcp-session-id"));
    let init_val: Value = serde_json::from_str(&body_init).unwrap();
    assert_eq!(init_val["result"]["serverInfo"]["name"], "ai-mcp-ssh");
    assert_eq!(init_val["result"]["protocolVersion"], "2025-03-26");

    // Notification returns 202 Accepted.
    let (status_notif, _, _) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    assert_eq!(status_notif, 202);

    // tools/list returns `ssh_exec`.
    let (status_list, _, body_list) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    assert_eq!(status_list, 200);
    let list_val: Value = serde_json::from_str(&body_list).unwrap();
    assert_eq!(list_val["result"]["tools"][0]["name"], "ssh_exec");

    // tools/call invokes ssh with exact key, user, host, port, and `-- <command>`.
    let (status_call, _, body_call) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "ssh_exec",
                "arguments": { "command": "uname -a" }
            }
        }),
    );
    assert_eq!(status_call, 200);
    let call_val: Value = serde_json::from_str(&body_call).unwrap();
    assert_eq!(call_val["result"]["isError"], false);
    assert_eq!(call_val["result"]["structuredContent"]["exit_code"], 0);
    let stdout = call_val["result"]["structuredContent"]["stdout"]
        .as_str()
        .unwrap();
    assert!(stdout.contains(&format!("|-i|{}", key_file.display())));
    assert!(stdout.contains("|-p|2222|deploy@203.0.113.42|--|uname -a"));
    assert!(stdout.contains("executed=uname -a"));

    // Non-zero exit code returns stdout, stderr, and exit_code cleanly.
    let (status_fail, _, body_fail) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "ssh_exec",
                "arguments": { "command": "fail-exit-7" }
            }
        }),
    );
    assert_eq!(status_fail, 200);
    let fail_val: Value = serde_json::from_str(&body_fail).unwrap();
    assert_eq!(fail_val["result"]["structuredContent"]["exit_code"], 7);
    assert!(fail_val["result"]["structuredContent"]["stdout"]
        .as_str()
        .unwrap()
        .contains("stdout-before-fail"));
    assert!(fail_val["result"]["structuredContent"]["stderr"]
        .as_str()
        .unwrap()
        .contains("stderr-detail"));

    // Chunked transfer-encoding works cleanly.
    let ping_json = r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#;
    let chunked_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {staged_auth}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        ping_json.len(),
        ping_json
    );
    let (status_chunked, _, body_chunked) =
        http_raw_exchange(UnixStream::connect(&host_sock).unwrap(), &chunked_req);
    assert_eq!(status_chunked, 200);
    let chunked_val: Value = serde_json::from_str(&body_chunked).unwrap();
    assert_eq!(chunked_val["id"], 5);

    // Timeout kills slow command and reports timed_out: true.
    let (status_to, _, body_to) = http_post_json(
        UnixStream::connect(&host_sock).unwrap(),
        "/mcp",
        Some(("Authorization", &staged_auth)),
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "ssh_exec",
                "arguments": { "command": "sleep-long", "timeout_secs": 1 }
            }
        }),
    );
    assert_eq!(status_to, 200);
    let to_val: Value = serde_json::from_str(&body_to).unwrap();
    assert_eq!(to_val["result"]["structuredContent"]["timed_out"], true);
    assert_eq!(to_val["result"]["isError"], true);

    // 5. Also verify container-side `mcp-tunnel.js` works end-to-end when Node.js is available.
    if Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        let ready_file = tmp.path().join("tunnel.ready");
        // Find an ephemeral free loopback port for this test.
        let free_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut tunnel_child = Command::new("node")
            .arg(sock_dir.join("mcp-tunnel.js"))
            .arg(&ready_file)
            .arg(format!("{free_port}:{}", host_sock.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready_file.exists(), "mcp-tunnel.js did not create ready file");

        let (st_node, _, body_node) = http_post_json(
            TcpStream::connect(("127.0.0.1", free_port)).unwrap(),
            "/mcp",
            Some(("Authorization", &staged_auth)),
            &json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "ssh_exec",
                    "arguments": { "command": "echo via-node-tunnel" }
                }
            }),
        );
        let _ = tunnel_child.kill();
        let _ = tunnel_child.wait();
        assert_eq!(st_node, 200);
        let node_val: Value = serde_json::from_str(&body_node).unwrap();
        assert!(node_val["result"]["structuredContent"]["stdout"]
            .as_str()
            .unwrap()
            .contains("executed=echo via-node-tunnel"));
    }

    // 6. Dropping `StagedMcpServers` cleans up the temp staging directory completely.
    let staging_parent = staged_cfg_path.parent().unwrap().to_path_buf();
    drop(staged);
    assert!(
        !staging_parent.exists(),
        "staging directory should be removed on drop"
    );
    server.shutdown();
}

#[test]
fn cli_swarm_e2e_forwards_mcp_servers_and_api_key_mechanically_to_coordinator_and_workers() {
    let tmp = TempDir::new("cli-swarm-mcp-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let fake_bin = tmp.path().join("bin");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    // Init git repository with an initial commit.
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
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "# mcp swarm test\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

    // Start a real SSH MCP server backed by a fake ssh script.
    let (key_file, fake_ssh) = make_fake_ssh(tmp.path());
    let secret_key = "swarm-super-secret-api-key-777";
    let (auth_header, auth_prefix) = resolve_server_auth_header_and_prefix(None, None);
    let ssh_server = spawn_ssh_mcp_server(SshMcpConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        ssh_key_file: key_file,
        ssh_user: "ciuser".to_string(),
        ssh_host: "198.51.100.77".to_string(),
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
            r#"name: mcp-demo
cwd: .
commdir: ./comms
prompt: Verify MCP access
limits:
  max_concurrent_agents: 1
  max_total_agents: 2
coordinator:
  name: coordinator
  max_iterations: 4
agents:
  - name: coder
    count: 1
    max_iterations: 2
    prompt: Run remote check via MCP
mcp_servers:
  - name: remote-ssh
    url: {}
    api_key_env: MY_SWARM_SSH_KEY
    description: Run commands on the remote test host
"#,
            ssh_server.mcp_url()
        ),
    )
    .unwrap();

    let ai_bin = env!("CARGO_BIN_EXE_ai");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.display());

    // 1. Invoking `ai swarm` without MY_SWARM_SSH_KEY set fails cleanly before launching anything.
    let missing_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env_remove("MY_SWARM_SSH_KEY")
        .args(["swarm", "--dry-run", project_yaml.to_str().unwrap(), "feature/mcp-test"])
        .output()
        .unwrap();
    assert!(!missing_out.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        missing_stderr.contains("MY_SWARM_SSH_KEY"),
        "expected missing env var error, got: {missing_stderr}"
    );

    // 2. `ai swarm --dry-run` with MY_SWARM_SSH_KEY set succeeds, mentions the MCP server and
    //    tunnel mount, and NEVER leaks the secret key value to stdout or stderr!
    let dry_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("MY_SWARM_SSH_KEY", secret_key)
        .args(["swarm", "--dry-run", project_yaml.to_str().unwrap(), "feature/mcp-test"])
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    let dry_stderr = String::from_utf8_lossy(&dry_out.stderr);
    assert!(dry_stdout.contains("# MCP servers:"));
    assert!(dry_stdout.contains("remote-ssh"));
    assert!(dry_stdout.contains("MY_SWARM_SSH_KEY"));
    assert!(dry_stdout.contains(MCP_SOCKET_CONTAINER_DIR));
    assert!(dry_stdout.contains("mcp-tunnel.js"));
    assert!(
        !dry_stdout.contains(secret_key) && !dry_stderr.contains(secret_key),
        "secret API key must NEVER appear in --dry-run output!"
    );

    // 3. Full `ai swarm` run with a fake `docker` binary that verifies BOTH coordinator and worker
    //    receive staged `mcp_config.json` with the API key, never receive the key in prompt/CLI args,
    //    and can actually make authenticated calls over the mounted `/run/isolate-mcp/0.sock`!
    let verify_log = tmp.path().join("mcp-verify.log");
    let coord_turn_file = tmp.path().join("coord-turn.txt");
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
  const joined = args.join(' ');
  if (joined.includes('ai.isolate.net_init')) {{
    process.stdout.write('1\n');
  }} else if (joined.includes('ai.isolate.comms')) {{
    process.stdout.write('1\n');
  }} else {{
    process.stdout.write('ok\n');
  }}
  process.exit(0);
}}

if (args[0] === 'stop') {{
  process.exit(0);
}}

if (args[0] !== 'run') {{
  process.exit(0);
}}

// Comms server container?
if (args.includes('/usr/local/sbin/isolate-comms-server')) {{
  // Find the host socket directory mounted at /run/isolate-comms
  let sockDir = null;
  for (let i = 0; i < args.length; i++) {{
    if (args[i] === '-v' && args[i + 1] && args[i + 1].endsWith(':/run/isolate-comms')) {{
      sockDir = args[i + 1].slice(0, -':/run/isolate-comms'.length);
    }}
  }}
  const sockPath = path.join(sockDir, 'comms.sock');
  const srv = http.createServer((req, res) => {{
    res.writeHead(200, {{ 'Content-Type': 'application/json' }});
    res.end(JSON.stringify({{ ok: true }}));
  }});
  srv.listen(sockPath);
  process.on('SIGTERM', () => {{ srv.close(() => process.exit(0)); }});
  process.on('SIGINT', () => {{ srv.close(() => process.exit(0)); }});
  return;
}}

// Agent container (coordinator or worker):
// 1. Ensure the raw secret key was NOT passed anywhere on the docker CLI or inside the LLM prompt!
for (const a of args) {{
  if (a.includes(secretKey)) {{
    process.stderr.write('SECURITY FAILURE: raw API key appeared in container CLI args/prompt!\n');
    process.exit(99);
  }}
}}

let agentName = '';
let agentRole = 'worker';
let mcpConfigHostPath = null;
let mcpSockHostDir = null;
for (let i = 0; i < args.length; i++) {{
  if (args[i] === '-e' && args[i + 1]) {{
    if (args[i + 1].startsWith('ISOLATE_AGENT_NAME=')) {{
      agentName = args[i + 1].slice('ISOLATE_AGENT_NAME='.length);
    }}
    if (args[i + 1].startsWith('ISOLATE_SWARM_ROLE=')) {{
      agentRole = args[i + 1].slice('ISOLATE_SWARM_ROLE='.length);
    }}
  }}
  if (args[i] === '-v' && args[i + 1]) {{
    const spec = args[i + 1];
    if (spec.endsWith(':/run/isolate-mcp')) {{
      mcpSockHostDir = spec.slice(0, -':/run/isolate-mcp'.length);
    }}
    if (spec.includes('mcp_config.json:/run/isolate-seed/')) {{
      mcpConfigHostPath = spec.split(':')[0];
    }}
  }}
}}

if (!mcpConfigHostPath || !fs.existsSync(mcpConfigHostPath)) {{
  process.stderr.write(`MISSING mcp_config.json mount for ${{agentName}}\n`);
  process.exit(98);
}}
if (!mcpSockHostDir || !fs.existsSync(path.join(mcpSockHostDir, '0.sock'))) {{
  process.stderr.write(`MISSING /run/isolate-mcp/0.sock mount for ${{agentName}}\n`);
  process.exit(97);
}}

const mcpCfg = JSON.parse(fs.readFileSync(mcpConfigHostPath, 'utf8'));
const authVal = mcpCfg.mcpServers['remote-ssh'].headers.Authorization;
const sockPath = path.join(mcpSockHostDir, '0.sock');

// Make a real authenticated MCP tools/call over the forwarded Unix socket!
const payload = JSON.stringify({{
  jsonrpc: '2.0',
  id: 1,
  method: 'tools/call',
  params: {{ name: 'ssh_exec', arguments: {{ command: `whoami-${{agentName}}` }} }}
}});

const req = http.request({{
  socketPath: sockPath,
  path: '/mcp',
  method: 'POST',
  headers: {{
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(payload),
    'Authorization': authVal
  }}
}}, (res) => {{
  const chunks = [];
  res.on('data', (c) => chunks.push(c));
  res.on('end', () => {{
    const body = Buffer.concat(chunks).toString('utf8');
    if (res.statusCode !== 200 || !body.includes(`executed=whoami-${{agentName}}`)) {{
      process.stderr.write(`MCP call failed for ${{agentName}}: status=${{res.statusCode}} body=${{body}}\n`);
      process.exit(96);
    }}
    fs.appendFileSync(verifyLog, `${{agentRole}}:${{agentName}}:mcp-ok\n`);

    if (agentRole === 'coordinator') {{
      let turn = 0;
      try {{ turn = parseInt(fs.readFileSync(coordTurnFile, 'utf8'), 10) || 0; }} catch (_) {{}}
      turn += 1;
      fs.writeFileSync(coordTurnFile, String(turn));
      if (turn === 1) {{
        process.stdout.write(
          '<ai_coordinator_status>\n<done>false</done>\n<summary>Launched coder</summary>\n' +
          '<actions>\n- action: start\n  role: coder\n  task: verify mcp\n</actions>\n' +
          '<wait>all</wait>\n<next_steps>finish</next_steps>\n</ai_coordinator_status>\n'
        );
      }} else {{
        process.stdout.write(
          '<ai_coordinator_status>\n<done>true</done>\n<summary>All verified</summary>\n' +
          '<actions>[]</actions>\n<wait>none</wait>\n<next_steps></next_steps>\n</ai_coordinator_status>\n'
        );
      }}
    }} else {{
      process.stdout.write(
        '<ai_agent_status>\n<done>true</done>\n<summary>Verified SSH MCP</summary>\n' +
        '<next_steps></next_steps>\n<commit_message>test: verified mcp</commit_message>\n</ai_agent_status>\n'
      );
    }}
    process.exit(0);
  }});
}});
req.on('error', (err) => {{
  process.stderr.write(`MCP socket error for ${{agentName}}: ${{err.message}}\n`);
  process.exit(95);
}});
req.write(payload);
req.end();
"#,
        verify_log = verify_log.to_string_lossy(),
        coord_turn_file = coord_turn_file.to_string_lossy(),
        secret_key = secret_key
    );
    fs::write(&fake_docker, docker_script).unwrap();
    fs::set_permissions(&fake_docker, fs::Permissions::from_mode(0o755)).unwrap();

    let swarm_out = Command::new(ai_bin)
        .env("HOME", &home)
        .env("PATH", &test_path)
        .env("MY_SWARM_SSH_KEY", secret_key)
        .args(["swarm", "--no-prompt", project_yaml.to_str().unwrap(), "feature/mcp-test"])
        .output()
        .unwrap();

    let swarm_stdout = String::from_utf8_lossy(&swarm_out.stdout);
    let swarm_stderr = String::from_utf8_lossy(&swarm_out.stderr);
    assert!(
        swarm_out.status.success(),
        "ai swarm failed:\nstdout:\n{swarm_stdout}\nstderr:\n{swarm_stderr}"
    );
    assert!(
        !swarm_stdout.contains(secret_key) && !swarm_stderr.contains(secret_key),
        "secret API key must NEVER be logged to stdout/stderr!"
    );

    let verified = fs::read_to_string(&verify_log).unwrap();
    assert!(
        verified.contains("coordinator:coordinator:mcp-ok"),
        "expected coordinator MCP call verification, got:\n{verified}"
    );
    assert!(
        verified.contains("worker:coder-1:mcp-ok"),
        "expected worker MCP call verification, got:\n{verified}"
    );

    ssh_server.shutdown();
}

#[test]
fn ai_mcp_ssh_binary_validates_cli_and_missing_api_key() {
    let bin = env!("CARGO_BIN_EXE_ai-mcp-ssh");
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("--key"));
    assert!(help_text.contains("--user"));
    assert!(help_text.contains("--host"));
    assert!(help_text.contains("--api-key-env"));

    let tmp = TempDir::new("ssh-bin-missing-key");
    let key_file = tmp.path().join("key");
    fs::write(&key_file, "fake").unwrap();

    let missing_api_key = Command::new(bin)
        .env_remove("AI_MCP_SSH_API_KEY")
        .args([
            "--key",
            key_file.to_str().unwrap(),
            "--user",
            "ubuntu",
            "--host",
            "192.0.2.10",
        ])
        .output()
        .unwrap();
    assert!(!missing_api_key.status.success());
    let stderr = String::from_utf8_lossy(&missing_api_key.stderr);
    assert!(
        stderr.contains("AI_MCP_SSH_API_KEY"),
        "unexpected stderr: {stderr}"
    );
}
